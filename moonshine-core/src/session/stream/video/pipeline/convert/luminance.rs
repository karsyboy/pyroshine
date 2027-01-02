//! Optional, bounded HDR luminance measurement for conventional conversion.

use ash::vk::{self, AccessFlags as Access, PipelineStageFlags as Stage};
use pixelforge::VideoContext;

use super::gpu::{allocate, barrier, creating};

/// Layout shared with shaders/hdr_luminance.glsl.
const BINS: usize = 128;
const PEAKS: usize = 2 * BINS;
const WORDS: usize = PEAKS + 6;
const SIZE: u64 = (WORDS * size_of::<u32>()) as u64;

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(in crate::session::stream::video::pipeline) struct LuminanceSample {
	histogram: [u32; BINS],
	maxrgb_histogram: [u32; BINS],
	pixels: u32,
	pub(in crate::session::stream::video::pipeline) peak_nits: f32,
	pub(in crate::session::stream::video::pipeline) max_rgb_nits: f32,
	pub(in crate::session::stream::video::pipeline) channel_peaks: [f32; 3],
	pub(in crate::session::stream::video::pipeline) average_maxrgb_nits: f32,
}

impl LuminanceSample {
	#[cfg(test)]
	pub(super) fn histogram(&self) -> &[u32; BINS] {
		&self.histogram
	}

	#[cfg(test)]
	pub(in crate::session::stream::video::pipeline) fn test_sample(peak_nits: f32) -> Self {
		let mut words = [0; WORDS];
		words[0] = 1;
		words[BINS] = 1;
		words[PEAKS..PEAKS + 4].fill(peak_nits.to_bits());
		words[PEAKS + 4] = (peak_nits * 10.0).round() as u32;
		Self::from_words(&words, 1).unwrap()
	}

	fn from_words(words: &[u32; WORDS], pixels: u32) -> Option<Self> {
		let histogram = &words[..BINS];
		let maxrgb_histogram = &words[BINS..PEAKS];
		let peak_nits = f32::from_bits(words[PEAKS]);
		let channel_peaks = [1, 2, 3].map(|i| f32::from_bits(words[PEAKS + i]));
		let count = |bins: &[u32]| bins.iter().copied().map(u64::from).sum::<u64>();
		let sum = (u64::from(words[PEAKS + 5]) << 32) | u64::from(words[PEAKS + 4]);
		if pixels == 0
			|| count(histogram) != u64::from(pixels)
			|| count(maxrgb_histogram) != u64::from(pixels)
			|| !(0.0..=10_001.0).contains(&peak_nits)
			|| !channel_peaks.iter().all(|nits| (0.0..=10_001.0).contains(nits))
			|| sum > u64::from(pixels) * 100_000
		{
			return None;
		}
		Some(Self {
			histogram: histogram.try_into().expect("histogram size"),
			maxrgb_histogram: maxrgb_histogram.try_into().expect("histogram size"),
			pixels,
			peak_nits,
			max_rgb_nits: channel_peaks.into_iter().fold(0.0, f32::max),
			channel_peaks,
			average_maxrgb_nits: sum as f32 / (10.0 * pixels as f32),
		})
	}

	/// Midpoint of the nearest-rank luminance interval, in cd/m².
	pub(in crate::session::stream::video::pipeline) fn percentile_nits(&self, percentile: u32) -> f32 {
		self.percentile(&self.histogram, percentile)
	}

	/// MaxRGB percentiles must not exceed the measured maximum component.
	pub(in crate::session::stream::video::pipeline) fn maxrgb_percentile_nits(&self, percentile: u32) -> f32 {
		self.percentile(&self.maxrgb_histogram, percentile)
			.min(self.max_rgb_nits)
	}

	/// CM v2.9 uses the PQ-domain brightness distribution. Average only after
	/// converting the MaxRGB histogram bins to PQ, since PQ is nonlinear.
	pub(in crate::session::stream::video::pipeline) fn dolby_level1(&self) -> (u16, u16, u16) {
		static BINS_PQ: std::sync::LazyLock<[u16; BINS]> = std::sync::LazyLock::new(|| {
			std::array::from_fn(|bin| {
				let nits = if bin == 0 {
					0.125
				} else {
					0.25 * 2.0_f32.powf((bin as f32 - 0.5) / 8.0)
				};
				pq_code(nits)
			})
		});
		let peak = pq_code(self.max_rgb_nits);
		let first = self
			.maxrgb_histogram
			.iter()
			.position(|&count| count != 0)
			.expect("validated histogram");
		let minimum = if first == 0 {
			0
		} else {
			pq_code(0.25 * 2.0_f32.powf((first as f32 - 1.0) / 8.0))
		};
		let sum: u64 = self
			.maxrgb_histogram
			.iter()
			.zip(BINS_PQ.iter())
			.map(|(&count, &pq)| u64::from(count) * u64::from(pq.min(peak)))
			.sum();
		let average = (sum + u64::from(self.pixels / 2)) / u64::from(self.pixels);
		(minimum, peak, average as u16)
	}

	fn percentile(&self, histogram: &[u32; BINS], percentile: u32) -> f32 {
		debug_assert!((1..=100).contains(&percentile));
		let rank = (u64::from(self.pixels) * u64::from(percentile)).div_ceil(100);
		let mut seen = 0;
		for (bin, &count) in histogram.iter().enumerate() {
			seen += u64::from(count);
			if seen >= rank {
				return if bin == 0 {
					0.125
				} else {
					0.25 * 2.0_f32.powf((bin as f32 - 0.5) / 8.0)
				};
			}
		}
		unreachable!("validated histogram and percentile")
	}
}

pub(in crate::session::stream::video::pipeline) fn pq_code(nits: f32) -> u16 {
	let p = (nits.clamp(0.0, 10_000.0) / 10_000.0).powf(2610.0 / 16384.0);
	let pq = ((3424.0 / 4096.0 + 2413.0 / 128.0 * p) / (1.0 + 2392.0 / 128.0 * p)).powf(2523.0 / 32.0);
	(pq * 4095.0).round() as u16
}

/// One slot is sufficient: the converter already owns one command buffer and
/// observes its timeline before starting the next conversion. The shader only
/// touches GPU-local memory. One small transfer supplies the host snapshot.
pub(super) struct LuminanceSlot {
	pub(super) gpu: vk::Buffer,
	gpu_memory: vk::DeviceMemory,
	host: vk::Buffer,
	host_memory: vk::DeviceMemory,
	mapping: *const [u32; WORDS],
}

impl LuminanceSlot {
	pub(super) fn new(context: &VideoContext) -> Result<Self, String> {
		let mut slot = Self {
			gpu: vk::Buffer::null(),
			gpu_memory: vk::DeviceMemory::null(),
			host: vk::Buffer::null(),
			host_memory: vk::DeviceMemory::null(),
			mapping: std::ptr::null(),
		};
		if let Err(error) = slot.create(context) {
			// SAFETY: this slot has never been submitted.
			unsafe { slot.destroy(context.device()) };
			return Err(error);
		}
		Ok(slot)
	}

	fn create(&mut self, context: &VideoContext) -> Result<(), String> {
		let device = context.device();
		let info = vk::BufferCreateInfo::default()
			.size(SIZE)
			.sharing_mode(vk::SharingMode::EXCLUSIVE);
		let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
		// SAFETY: objects are stored as they are created, so the caller can
		// destroy a partially created slot. Nothing uses the slot yet.
		unsafe {
			self.gpu = device
				.create_buffer(
					&info.usage(
						vk::BufferUsageFlags::STORAGE_BUFFER
							| vk::BufferUsageFlags::TRANSFER_SRC
							| vk::BufferUsageFlags::TRANSFER_DST,
					),
					None,
				)
				.map_err(creating("luminance storage buffer"))?;
			self.gpu_memory = allocate(
				context,
				device.get_buffer_memory_requirements(self.gpu),
				&[vk::MemoryPropertyFlags::DEVICE_LOCAL],
				"luminance storage memory",
			)?;
			device
				.bind_buffer_memory(self.gpu, self.gpu_memory, 0)
				.map_err(creating("bind luminance storage"))?;
			self.host = device
				.create_buffer(&info.usage(vk::BufferUsageFlags::TRANSFER_DST), None)
				.map_err(creating("luminance readback buffer"))?;
			self.host_memory = allocate(
				context,
				device.get_buffer_memory_requirements(self.host),
				&[host | vk::MemoryPropertyFlags::HOST_CACHED, host],
				"luminance readback memory",
			)?;
			device
				.bind_buffer_memory(self.host, self.host_memory, 0)
				.map_err(creating("bind luminance readback"))?;
			self.mapping = device
				.map_memory(self.host_memory, 0, SIZE, vk::MemoryMapFlags::empty())
				.map_err(creating("map luminance readback"))?
				.cast();
		}
		Ok(())
	}

	fn buffer_barrier(buffer: vk::Buffer, src: Access, dst: Access) -> vk::BufferMemoryBarrier<'static> {
		vk::BufferMemoryBarrier::default()
			.buffer(buffer)
			.size(SIZE)
			.src_access_mask(src)
			.dst_access_mask(dst)
			.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
	}

	/// SAFETY: the converter owns an idle slot and a recording command buffer.
	pub(super) unsafe fn record_clear(&self, device: &ash::Device, cmd: vk::CommandBuffer) {
		unsafe {
			device.cmd_fill_buffer(cmd, self.gpu, 0, SIZE, 0);
			let cleared = Self::buffer_barrier(
				self.gpu,
				Access::TRANSFER_WRITE,
				Access::SHADER_READ | Access::SHADER_WRITE,
			);
			barrier(device, cmd, (Stage::TRANSFER, Stage::COMPUTE_SHADER), &[cleared], &[]);
		}
	}

	/// SAFETY: the dispatch writing this slot precedes this command.
	pub(super) unsafe fn record_copy(&self, device: &ash::Device, cmd: vk::CommandBuffer) {
		unsafe {
			let measured = Self::buffer_barrier(self.gpu, Access::SHADER_WRITE, Access::TRANSFER_READ);
			barrier(device, cmd, (Stage::COMPUTE_SHADER, Stage::TRANSFER), &[measured], &[]);
			device.cmd_copy_buffer(cmd, self.gpu, self.host, &[vk::BufferCopy::default().size(SIZE)]);
			let copied = Self::buffer_barrier(self.host, Access::TRANSFER_WRITE, Access::HOST_READ);
			barrier(device, cmd, (Stage::TRANSFER, Stage::HOST), &[copied], &[]);
		}
	}

	/// SAFETY: the submission that copied into this slot completed successfully.
	pub(super) unsafe fn sample(&self, pixels: u32) -> Option<LuminanceSample> {
		// The host-coherent copy is visible via the transfer-to-host barrier.
		LuminanceSample::from_words(unsafe { &*self.mapping }, pixels)
	}

	/// SAFETY: no submission still references the slot.
	pub(super) unsafe fn destroy(&mut self, device: &ash::Device) {
		unsafe {
			if !self.mapping.is_null() {
				device.unmap_memory(self.host_memory);
			}
			device.destroy_buffer(self.host, None);
			device.free_memory(self.host_memory, None);
			device.destroy_buffer(self.gpu, None);
			device.free_memory(self.gpu_memory, None);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hdr_luminance_validates_sample_and_uses_nearest_rank() {
		let mut words = [0; WORDS];
		assert!(LuminanceSample::from_words(&words, 3).is_none());
		words[0] = 100;
		words[81] = 1;
		words[BINS] = 100;
		words[BINS + 89] = 1;
		words[PEAKS] = 256.0f32.to_bits();
		words[PEAKS + 1] = 512.0f32.to_bits();
		words[PEAKS + 4] = 5120;
		let sample = LuminanceSample::from_words(&words, 101).unwrap();
		assert_eq!(sample.percentile_nits(99), 0.125);
		assert!((256.0..279.2).contains(&sample.percentile_nits(100)));
		assert_eq!(sample.peak_nits, 256.0);
		assert_eq!(sample.max_rgb_nits, 512.0);
		words[PEAKS] = f32::NAN.to_bits();
		assert!(LuminanceSample::from_words(&words, 101).is_none());
	}
}
