//! Safe, deliberately small wrapper around the PyroWave 1.1 C API (upstream
//! 1.0 plus the color-metadata and overlay-layer additions of
//! `vendor/pyrowave-patches/`).
//!
//! The shared library is loaded at runtime. This keeps the conventional Vulkan
//! Video codecs usable on systems where PyroWave is not installed, while the
//! package definition still builds and pins the vendored source.

use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::os::fd::{AsFd, AsRawFd, IntoRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ash::vk;
use libloading::Library;
use pixelforge::VideoContext;

use super::format::{
	BitDepth, ChromaFormat, ColorPrimaries, ColorRange, MatrixCoefficients, NegotiatedVideoFormat, TransferFunction,
};
use super::pipeline::dmabuf::same_buffer;

/// Import-cache counters, reported only every five seconds.
#[derive(Default, Debug, Clone, Copy)]
struct ImportCacheStats {
	hit: u64,
	miss: u64,
	recreate: u64,
	evict: u64,
}
use super::pipeline::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace, MAX_OVERLAYS, OverlayContent, OverlayFormat};
use serde::{Deserialize, Serialize};

/// Upstream of the generated `vendor/pyrowave` tree and its base revision
/// (`vendor/pyrowave-patches/UPSTREAM`, checked by `check-vendor-pins.py`).
pub(crate) const SOURCE_URL: &str = "https://github.com/Themaister/pyrowave";
pub(crate) const SOURCE_REVISION: &str = "a32b05e03d70826b19d4d11ff74fe166ed74371b";
/// Where the local changes on top of [`SOURCE_REVISION`] live.
pub(crate) const SOURCE_PATCHES: &str = "vendor/pyrowave-patches";
/// Wire-v1 clients cap a reassembled PyroWave frame at 3 MiB.
const PYROWAVE_MAX_FRAME_BYTES: usize = 3 * 1024 * 1024;
const QUALITY_REFERENCE_4K_420_SDR_BYTES: u64 = 400_000;

/// Quality-oriented tuning seed shared with the client default model. This is
/// diagnostic guidance, not a codec limit or a replacement for manual bitrate.
pub(crate) fn quality_reference_frame_bytes(
	width: u32,
	height: u32,
	chroma: ChromaFormat,
	bit_depth: BitDepth,
) -> usize {
	let mut bytes = QUALITY_REFERENCE_4K_420_SDR_BYTES
		.saturating_mul(u64::from(width))
		.saturating_mul(u64::from(height))
		/ (3840 * 2160);
	if chroma == ChromaFormat::Yuv444 {
		// PyroWave's checked-in objective/subjective evaluation measured a
		// roughly 15-20% 4:4:4 penalty at equal luminance quality.
		bytes = bytes.saturating_mul(6) / 5;
	}
	if bit_depth == BitDepth::Ten {
		// The codec's preliminary HDR evaluation uses about 20% headroom. This
		// remains a tuning seed rather than a universal compression ratio.
		bytes = bytes.saturating_mul(6) / 5;
	}
	usize::try_from(bytes).unwrap_or(usize::MAX) & !3
}
const API_VERSION: (u32, u32, u32) = (1, 1, 0);

type ResultCode = i32;
const SUCCESS: ResultCode = 0;

/// The bytes each frame of a `bitrate` stream may take, or `None` outside wire v1's 1 KiB to
/// 3 MiB frames.
pub(crate) fn wire_v1_frame_budget(bitrate: usize, fps: u32) -> Option<usize> {
	let divisor = (fps as usize).checked_mul(8)?;
	let bytes = bitrate.checked_div(divisor)? & !3;
	(1024..=PYROWAVE_MAX_FRAME_BYTES - 8).contains(&bytes).then_some(bytes)
}

/// Matches `PyroWave::BitstreamPacket` in `vendor/pyrowave/pyrowave_bitstream.hpp`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawBitstreamPacket {
	pub(crate) offset_u32: u32,
	pub(crate) num_words: u32,
}

/// Construct the 8-byte little-endian `BitstreamSequenceHeader` matching
/// `vendor/pyrowave/pyrowave_encoder.cpp` and `vendor/pyrowave/pyrowave_c.cpp`.
pub(crate) fn build_sequence_header(
	width: u32,
	height: u32,
	sequence: u32,
	total_blocks: usize,
	chroma: ChromaFormat,
	hdr: bool,
	narrow_range: bool,
) -> Result<[u8; 8], &'static str> {
	if width == 0 || width > (1 << 14) || height == 0 || height > (1 << 14) {
		return Err("PyroWave dimensions exceed 14-bit sequence header range");
	}
	if total_blocks >= (1 << 24) {
		return Err("PyroWave block count exceeds 24-bit sequence header range");
	}
	let word0: u32 = ((width - 1) & 0x3fff) | (((height - 1) & 0x3fff) << 14) | ((sequence & 0x7) << 28) | (1u32 << 31);
	let hdr_bit = u32::from(hdr);
	let narrow_bit = u32::from(narrow_range);
	let chroma_bit = u32::from(chroma == ChromaFormat::Yuv444);
	// code = BITSTREAM_EXTENDED_CODE_START_OF_FRAME (0), chroma_siting = CHROMA_SITING_CENTER (0).
	let word1: u32 = (total_blocks as u32 & 0x00ff_ffff)
		| (chroma_bit << 26)
		| (hdr_bit << 27)
		| (hdr_bit << 28)
		| (hdr_bit << 29)
		| (narrow_bit << 30);
	let mut bytes = [0u8; 8];
	bytes[..4].copy_from_slice(&word0.to_le_bytes());
	bytes[4..8].copy_from_slice(&word1.to_le_bytes());
	Ok(bytes)
}

/// Persistently mapped raw PyroWave encoder output for the most recently
/// completed frame. Borrows the encoder so no new submission can overwrite the
/// mapped host readback buffers while shards are copied out.
pub(crate) struct MappedPyroWaveFrame<'a> {
	header: [u8; 8],
	meta: &'a [RawBitstreamPacket],
	bitstream: &'a [u8],
	/// Total wire-v1 frame size in bytes (8-byte sequence header + all non-zero blocks).
	total_bytes: usize,
	/// Byte length of the contiguous block prefix `bitstream[..len]` when the GPU
	/// packer laid out every non-zero block back-to-back from offset 0 with no gaps.
	contiguous_bytes: Option<usize>,
	pub(crate) import: Duration,
	pub(crate) submit: Duration,
	pub(crate) encode_wait: Duration,
}

impl<'a> MappedPyroWaveFrame<'a> {
	#[cfg(test)]
	#[allow(clippy::too_many_arguments)]
	pub(crate) fn from_raw(
		width: u32,
		height: u32,
		chroma: ChromaFormat,
		hdr: bool,
		narrow_range: bool,
		meta: &'a [RawBitstreamPacket],
		bitstream: &'a [u8],
		import: Duration,
		submit: Duration,
		encode_wait: Duration,
	) -> Result<Self, &'static str> {
		Self::from_raw_inner(
			width,
			height,
			chroma,
			hdr,
			narrow_range,
			meta,
			bitstream,
			false,
			import,
			submit,
			encode_wait,
		)
	}

	/// Build a mapped frame from PyroWave's GPU packer (`block_packing.comp`),
	/// whose `atomicAdd` allocator assigns strictly disjoint word ranges starting
	/// at offset 0. When `max_end_words == total_words`, `bitstream[..total_words * 4]`
	/// is a gap-free, overlap-free sequence of all non-zero blocks.
	#[allow(clippy::too_many_arguments)]
	pub(crate) fn from_gpu_raw(
		width: u32,
		height: u32,
		chroma: ChromaFormat,
		hdr: bool,
		narrow_range: bool,
		meta: &'a [RawBitstreamPacket],
		bitstream: &'a [u8],
		import: Duration,
		submit: Duration,
		encode_wait: Duration,
	) -> Result<Self, &'static str> {
		Self::from_raw_inner(
			width,
			height,
			chroma,
			hdr,
			narrow_range,
			meta,
			bitstream,
			true,
			import,
			submit,
			encode_wait,
		)
	}

	#[allow(clippy::too_many_arguments)]
	fn from_raw_inner(
		width: u32,
		height: u32,
		chroma: ChromaFormat,
		hdr: bool,
		narrow_range: bool,
		meta: &'a [RawBitstreamPacket],
		bitstream: &'a [u8],
		assume_disjoint: bool,
		import: Duration,
		submit: Duration,
		encode_wait: Duration,
	) -> Result<Self, &'static str> {
		let first = meta.first().ok_or("PyroWave mapped metadata is empty")?;
		let seq_offset = (first.offset_u32 as usize)
			.checked_mul(4)
			.ok_or("PyroWave block 0 offset overflow")?;
		let seq_word = bitstream
			.get(seq_offset..seq_offset.checked_add(4).ok_or("PyroWave block 0 offset overflow")?)
			.ok_or("PyroWave block 0 header lies outside mapped bitstream")?;
		let sequence = (u32::from_le_bytes(seq_word.try_into().unwrap()) >> 28) & 0x7;

		if meta.len() > (1 << 30) {
			return Err("PyroWave mapped metadata exceeds frame block limit");
		}
		let max_bitstream_words = (bitstream.len() / 4) as u64;
		let (total_words, non_zero_blocks, max_end_words, has_too_short) = scan_meta_packets(meta);
		if has_too_short {
			return Err("PyroWave block shorter than 8-byte header");
		}
		if max_end_words > max_bitstream_words {
			return Err("PyroWave block lies outside mapped bitstream");
		}
		let total_bytes = total_words
			.checked_mul(4)
			.and_then(|bytes| bytes.checked_add(8))
			.and_then(|bytes| usize::try_from(bytes).ok())
			.ok_or("PyroWave total frame size overflow")?;
		if total_bytes > PYROWAVE_MAX_FRAME_BYTES {
			return Err("PyroWave frame exceeds wire-v1 3 MiB limit");
		}
		let header = build_sequence_header(width, height, sequence, non_zero_blocks, chroma, hdr, narrow_range)?;
		let contiguous_bytes = (assume_disjoint && max_end_words == total_words).then_some(total_bytes - 8);
		Ok(Self {
			header,
			meta,
			bitstream,
			total_bytes,
			contiguous_bytes,
			import,
			submit,
			encode_wait,
		})
	}

	pub(crate) fn header(&self) -> &[u8; 8] {
		&self.header
	}

	pub(crate) fn total_bytes(&self) -> usize {
		self.total_bytes
	}

	pub(crate) fn meta(&self) -> &'a [RawBitstreamPacket] {
		self.meta
	}

	pub(crate) fn bitstream(&self) -> &'a [u8] {
		self.bitstream
	}

	/// Contiguous block payload (`bitstream[..len]`) in GPU-allocation order when
	/// all non-zero blocks are packed back-to-back from offset 0 with no gaps.
	pub(crate) fn contiguous_payload(&self) -> Option<&'a [u8]> {
		self.contiguous_bytes.map(|len| &self.bitstream[..len])
	}

	pub(crate) fn blocks(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
		self.meta.iter().filter(|pkt| pkt.num_words != 0).map(|pkt| {
			let start = pkt.offset_u32 as usize * 4;
			let len = pkt.num_words as usize * 4;
			&self.bitstream[start..start + len]
		})
	}

	/// Materialize the contiguous wire-v1 frame (for browser WebTransport clients and tests).
	pub(crate) fn to_vec(&self) -> Vec<u8> {
		let mut out = Vec::with_capacity(self.total_bytes);
		out.extend_from_slice(&self.header);
		for block in self.blocks() {
			out.extend_from_slice(block);
		}
		out
	}
}

/// Branchless reduction over PyroWave's mapped `RawBitstreamPacket` table:
/// returns `(total_words, non_zero_blocks, max_end_words, has_too_short)`
/// where `has_too_short` is true iff any block has `num_words == 1`.
fn scan_meta_packets(meta: &[RawBitstreamPacket]) -> (u64, usize, u64, bool) {
	#[cfg(target_arch = "x86_64")]
	if meta.len() >= 4 && is_x86_feature_detected!("avx2") {
		// SAFETY: runtime AVX2 detection succeeded above.
		return unsafe { scan_meta_packets_avx2(meta) };
	}
	scan_meta_packets_scalar(meta)
}

fn scan_meta_packets_scalar(meta: &[RawBitstreamPacket]) -> (u64, usize, u64, bool) {
	let mut total_words: u64 = 0;
	let mut non_zero_blocks: usize = 0;
	let mut max_end_words: u64 = 0;
	let mut has_too_short = false;
	for pkt in meta {
		let nw = u64::from(pkt.num_words);
		let nz = u64::from(nw != 0);
		let nz_mask = 0u64.wrapping_sub(nz);
		let end_words = (u64::from(pkt.offset_u32) + nw) & nz_mask;
		max_end_words = max_end_words.max(end_words);
		has_too_short |= nw == 1;
		total_words += nw;
		non_zero_blocks += nz as usize;
	}
	(total_words, non_zero_blocks, max_end_words, has_too_short)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_meta_packets_avx2(meta: &[RawBitstreamPacket]) -> (u64, usize, u64, bool) {
	use std::arch::x86_64::*;

	let zero = _mm256_setzero_si256();
	let low32_mask = _mm256_set1_epi64x(0xffff_ffff);
	let ones_64 = _mm256_set1_epi64x(1);

	let mut total_acc = zero;
	let mut nz_acc = zero;
	let mut max_end_acc = zero;
	let mut has_one_acc = zero;

	let (chunks, remainder) = meta.as_chunks::<4>();
	for chunk in chunks {
		// SAFETY: `[RawBitstreamPacket; 4]` is 32 contiguous bytes (`#[repr(C)]`,
		// two `u32` fields per packet) and `_mm256_loadu_si256` permits any alignment.
		let v = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast::<__m256i>()) };
		let offs = _mm256_and_si256(v, low32_mask);
		let nws = _mm256_srli_epi64::<32>(v);

		let is_zero = _mm256_cmpeq_epi64(nws, zero);
		let is_one = _mm256_cmpeq_epi64(nws, ones_64);
		has_one_acc = _mm256_or_si256(has_one_acc, is_one);

		total_acc = _mm256_add_epi64(total_acc, nws);
		nz_acc = _mm256_add_epi64(nz_acc, _mm256_andnot_si256(is_zero, ones_64));

		// `offs + nws <= 2 * u32::MAX < i64::MAX`, so signed `cmpgt_epi64` is
		// exact for unsigned maximum comparison.
		let end = _mm256_andnot_si256(is_zero, _mm256_add_epi64(offs, nws));
		let gt = _mm256_cmpgt_epi64(end, max_end_acc);
		max_end_acc = _mm256_blendv_epi8(max_end_acc, end, gt);
	}

	let mut totals = [0u64; 4];
	let mut nzs = [0u64; 4];
	let mut ends = [0u64; 4];
	// SAFETY: stack arrays are 32 bytes each and unaligned stores require no alignment.
	unsafe {
		_mm256_storeu_si256(totals.as_mut_ptr().cast::<__m256i>(), total_acc);
		_mm256_storeu_si256(nzs.as_mut_ptr().cast::<__m256i>(), nz_acc);
		_mm256_storeu_si256(ends.as_mut_ptr().cast::<__m256i>(), max_end_acc);
	}

	let (tail_words, tail_nz, tail_max_end, tail_too_short) = scan_meta_packets_scalar(remainder);
	let total_words = totals.iter().sum::<u64>() + tail_words;
	let non_zero_blocks = nzs.iter().sum::<u64>() as usize + tail_nz;
	let max_end_words = ends.into_iter().fold(tail_max_end, u64::max);
	let has_too_short = (_mm256_movemask_epi8(has_one_acc) != 0) || tail_too_short;
	(total_words, non_zero_blocks, max_end_words, has_too_short)
}

type DeviceHandle = *mut c_void;
type EncoderHandle = *mut c_void;
type ImageHandle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct Uuid {
	uuid: [u8; vk::UUID_SIZE],
}

#[repr(C)]
struct EncoderCreateInfo {
	device: DeviceHandle,
	width: i32,
	height: i32,
	chroma: i32,
}

#[repr(C)]
struct ImageCreateInfo {
	device: DeviceHandle,
	external_handle: usize,
	handle_type: vk::ExternalMemoryHandleTypeFlags,
	image_create_info: *const vk::ImageCreateInfo<'static>,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ImageView {
	image: vk::Image,
	width: u32,
	height: u32,
	image_format: vk::Format,
	view_format: vk::Format,
	mip_level: u32,
	layer: u32,
	aspect: vk::ImageAspectFlags,
	swizzle: vk::ComponentSwizzle,
	layout: vk::ImageLayout,
}

#[repr(C)]
struct ScaledEncodeInfo {
	view: ImageView,
	input_color_space: vk::ColorSpaceKHR,
	output_color_space: vk::ColorSpaceKHR,
	intermediate_plane_format: vk::Format,
	ycbcr_chroma_midpoint: f32,
	force_linear_filtering: bool,
	skip_dither: bool,
	crop_rect: *const vk::Rect2D,
	/// API 1.0: zero is full range; narrow range applies to RGB input only.
	ycbcr_range: vk::SamplerYcbcrRange,
	/// API 1.0: bit depth for narrow-range code values; zero means 8.
	ycbcr_range_bit_depth: u32,
}

/// `pyrowave_overlay` (fork API 1.1): premultiplied 8-bit texels blended 1:1.
#[repr(C)]
struct Overlay {
	pixels: *const c_void,
	width: u32,
	height: u32,
	stride: u32,
	format: vk::Format,
	x: i32,
	y: i32,
	generation: u64,
}

/// `pyrowave_overlay_layer` (fork API 1.1).
#[repr(C)]
struct OverlayLayer {
	pixels: *const Overlay,
	view: ImageView,
	x: i32,
	y: i32,
	opacity: f32,
	opaque: bool,
}

#[repr(C)]
struct RateControl {
	maximum_bitstream_size: usize,
}

#[repr(C)]
struct ColorMetadata {
	color_primaries: u32,
	transfer_function: u32,
	ycbcr_transform: u32,
	ycbcr_range: u32,
	chroma_siting: u32,
}

/// Auto prefers graphics at normal priority; compute is an explicit opt-in.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PyroWaveQueueMode {
	#[default]
	Auto,
	Graphics,
	Compute,
}
impl PyroWaveQueueMode {
	fn flags(self) -> vk::QueueFlags {
		if self == Self::Compute {
			vk::QueueFlags::COMPUTE
		} else {
			vk::QueueFlags::GRAPHICS
		}
	}
}
// Compatibility creation starts on graphics, or on compute when HIGH global
// priority is requested and granted (Granite's HIGH priority only applies to
// async compute). Failure of an optional queue preference leaves graphics
// usable, including fallback API failure.
fn select_queue(
	mode: PyroWaveQueueMode,
	mut select: impl FnMut(vk::QueueFlags) -> ResultCode,
) -> (vk::QueueFlags, ResultCode) {
	let requested = mode.flags();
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
/// compute preference asks for it. Automatic stays on graphics at normal
/// priority: on AMD a GPU-bound game starved normal-priority compute (36 vs
/// 54 FPS, 2026-10-14), and HIGH-priority compute has not been measured yet.
fn requested_global_priority(mode: PyroWaveQueueMode) -> vk::QueueGlobalPriorityKHR {
	match mode {
		PyroWaveQueueMode::Compute => vk::QueueGlobalPriorityKHR::HIGH,
		PyroWaveQueueMode::Auto | PyroWaveQueueMode::Graphics => vk::QueueGlobalPriorityKHR::MEDIUM,
	}
}
type SetQueueType = unsafe extern "C" fn(DeviceHandle, vk::QueueFlags) -> ResultCode;
type ReportPerformance =
	unsafe extern "C" fn(DeviceHandle, unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char), *mut c_void, bool);

/// Exclusive codec stages reported by the pinned C API. Unknown/CPU/heap
/// records are ignored. Timestamp values describe execution intervals, while
/// encode_wait measures submission-to-readback latency, including queue wait.
#[derive(Default, Debug)]
struct GpuTimings {
	stages: [Option<f64>; 6],
	/// Device-to-host bitstream/metadata copy; reported by libraries that
	/// time it and kept out of the exclusive shader-stage sum.
	readback: Option<f64>,
}
impl GpuTimings {
	fn record(&mut self, message: &str) {
		let Some((tag, value)) = message.split_once(": ") else {
			return;
		};
		let index = ["DWT", "Quant", "Analyze", "Resolve", "Packing", "scale"]
			.iter()
			.position(|t| *t == tag);
		if index.is_none() && tag != "Readback" {
			return;
		}
		let Some(ms) = value
			.strip_suffix(" ms per frame")
			.and_then(|v| v.parse::<f64>().ok())
			.filter(|v| v.is_finite() && *v >= 0.0)
		else {
			return;
		};
		match index {
			Some(index) => self.stages[index] = Some(ms),
			None => self.readback = Some(ms),
		}
	}
	fn total(&self) -> Option<f64> {
		// DWT, Analyze, Resolve, and Packing are always emitted; Quant and
		// scale are optional because fused encoder paths fold them into DWT.
		let base: f64 = [self.stages[0], self.stages[2], self.stages[3], self.stages[4]]
			.into_iter()
			.sum::<Option<f64>>()?;
		let optional: f64 = [self.stages[1], self.stages[5]].into_iter().flatten().sum();
		Some(base + optional)
	}
}
unsafe extern "C" fn performance_callback(userdata: *mut c_void, message: *const std::ffi::c_char) {
	// SAFETY: report_performance_stats invokes this callback synchronously with
	// our stack-owned GpuTimings and a NUL-terminated temporary C string.
	if userdata.is_null() || message.is_null() {
		return;
	}
	let stats = unsafe { &mut *userdata.cast::<GpuTimings>() };
	if let Ok(message) = unsafe { CStr::from_ptr(message) }.to_str() {
		stats.record(message);
	}
}

type GetApiVersion = unsafe extern "C" fn(*mut u32, *mut u32, *mut u32);
type CreateDeviceByCompat = unsafe extern "C" fn(
	u32,
	u32,
	*const Uuid,
	*const Uuid,
	*const c_void,
	vk::QueueGlobalPriorityKHR,
	*mut DeviceHandle,
) -> ResultCode;
type ConfirmInterop = unsafe extern "C" fn(DeviceHandle) -> bool;
type GetGlobalPriority = unsafe extern "C" fn(DeviceHandle) -> vk::QueueGlobalPriorityKHR;
type DestroyDevice = unsafe extern "C" fn(DeviceHandle);
type CreateEncoder = unsafe extern "C" fn(*const EncoderCreateInfo, *mut EncoderHandle) -> ResultCode;
type DestroyEncoder = unsafe extern "C" fn(EncoderHandle);
type SetColorMetadata = unsafe extern "C" fn(EncoderHandle, *const ColorMetadata) -> ResultCode;
type CreateImage = unsafe extern "C" fn(*const ImageCreateInfo, *mut ImageHandle) -> ResultCode;
type DestroyImage = unsafe extern "C" fn(ImageHandle);
type GetImageView =
	unsafe extern "C" fn(ImageHandle, vk::ImageAspectFlags, vk::ImageUsageFlags, *mut ImageView) -> ResultCode;
type EncodeScaled = unsafe extern "C" fn(
	EncoderHandle,
	*const c_void,
	*const c_void,
	*const ScaledEncodeInfo,
	*const RateControl,
) -> ResultCode;
type EncodeScaledLayers = unsafe extern "C" fn(
	EncoderHandle,
	*const c_void,
	*const c_void,
	*const ScaledEncodeInfo,
	*const OverlayLayer,
	u32,
	*const RateControl,
) -> ResultCode;
type GetMappedRawBitstream =
	unsafe extern "C" fn(EncoderHandle, *mut *const c_void, *mut usize, *mut *const c_void, *mut usize) -> ResultCode;

struct Api {
	// Must outlive every copied symbol pointer below.
	_library: Library,
	create_device_by_compat: CreateDeviceByCompat,
	confirm_interop: ConfirmInterop,
	get_global_priority: GetGlobalPriority,
	set_queue_type: SetQueueType,
	report_performance: ReportPerformance,
	destroy_device: DestroyDevice,
	create_encoder: CreateEncoder,
	destroy_encoder: DestroyEncoder,
	set_color_metadata: SetColorMetadata,
	create_image: CreateImage,
	destroy_image: DestroyImage,
	get_image_view: GetImageView,
	encode_scaled: EncodeScaled,
	encode_scaled_layers: EncodeScaledLayers,
	get_mapped_raw_bitstream: GetMappedRawBitstream,
}

/// The pinned library's soname.
const LIBRARY_SONAME: &str = "libpyrowave-shared.so.1";

/// Where [`Api::load`] looks for the library, in order.
///
/// An explicit `MOONSHINE_PYROWAVE_LIBRARY` is the only candidate. Otherwise
/// the copy installed beside the executable (`<prefix>/bin/pyroshine` with
/// `<prefix>/lib/libpyrowave-shared.so.1`) comes first, so the server finds the
/// library it was released with however it is started: the portable install's
/// `/opt/pyroshine/bin/pyroshine` on `PATH` has no `LD_LIBRARY_PATH` from its
/// start script, and a packaged `/usr/bin/pyroshine` finds its own
/// `/usr/lib` copy. That directory is as trusted as the executable itself.
/// The dynamic loader's search follows.
fn library_candidates(override_path: Option<std::ffi::OsString>, executable: Option<&Path>) -> Vec<PathBuf> {
	if let Some(path) = override_path {
		return vec![path.into()];
	}
	let mut candidates = Vec::new();
	let bundled = executable
		.and_then(Path::parent)
		.and_then(Path::parent)
		.map(|prefix| prefix.join("lib").join(LIBRARY_SONAME));
	// Only an existing file: a missing one would only add noise to the error.
	if let Some(bundled) = bundled.filter(|path| path.is_file()) {
		candidates.push(bundled);
	}
	candidates.push(LIBRARY_SONAME.into());
	candidates.push("libpyrowave-shared.so".into());
	candidates
}

impl Api {
	fn load() -> Result<Rc<Self>, String> {
		let executable = std::env::current_exe().ok();
		let candidates = library_candidates(std::env::var_os("MOONSHINE_PYROWAVE_LIBRARY"), executable.as_deref());
		let mut errors = Vec::new();
		for candidate in candidates {
			// SAFETY: only the administrator's explicit override, the library
			// installed beside this executable and the dynamic loader's search
			// are loaded. Every symbol and the ABI version are checked before the
			// resulting safe wrapper is returned.
			let library = match unsafe { Library::new(&candidate) } {
				Ok(library) => library,
				Err(error) => {
					errors.push(format!("{}: {error}", candidate.display()));
					continue;
				},
			};
			// SAFETY: symbol types mirror pyrowave.h at the pinned 1.1.0 revision.
			unsafe {
				let version = *library
					.get::<GetApiVersion>(b"pyrowave_get_api_version\0")
					.map_err(|e| format!("{}: missing version symbol: {e}", candidate.display()))?;
				let mut major = 0;
				let mut minor = 0;
				let mut patch = 0;
				version(&mut major, &mut minor, &mut patch);
				if (major, minor, patch) != API_VERSION {
					return Err(format!(
						"{} has PyroWave API {major}.{minor}.{patch}; exactly {}.{}.{} is required",
						candidate.display(),
						API_VERSION.0,
						API_VERSION.1,
						API_VERSION.2
					));
				}

				macro_rules! symbol {
					($name:literal, $ty:ty) => {
						*library
							.get::<$ty>(concat!($name, "\0").as_bytes())
							.map_err(|e| format!("{}: missing {}: {e}", candidate.display(), $name))?
					};
				}
				let api = Self {
					create_device_by_compat: symbol!("pyrowave_create_device_by_compat", CreateDeviceByCompat),
					confirm_interop: symbol!("pyrowave_device_confirm_interop_support", ConfirmInterop),
					get_global_priority: symbol!("pyrowave_device_get_global_priority", GetGlobalPriority),
					set_queue_type: symbol!("pyrowave_device_set_queue_type", SetQueueType),
					report_performance: symbol!("pyrowave_device_report_performance_stats", ReportPerformance),
					destroy_device: symbol!("pyrowave_device_destroy", DestroyDevice),
					create_encoder: symbol!("pyrowave_encoder_create", CreateEncoder),
					destroy_encoder: symbol!("pyrowave_encoder_destroy", DestroyEncoder),
					set_color_metadata: symbol!("pyrowave_encoder_set_color_metadata", SetColorMetadata),
					create_image: symbol!("pyrowave_image_create", CreateImage),
					destroy_image: symbol!("pyrowave_image_destroy", DestroyImage),
					get_image_view: symbol!("pyrowave_image_get_image_view", GetImageView),
					encode_scaled: symbol!("pyrowave_encoder_encode_gpu_scaled", EncodeScaled),
					encode_scaled_layers: symbol!("pyrowave_encoder_encode_gpu_scaled_layers", EncodeScaledLayers),
					get_mapped_raw_bitstream: symbol!(
						"pyrowave_encoder_get_mapped_raw_bitstream",
						GetMappedRawBitstream
					),
					_library: library,
				};
				return Ok(Rc::new(api));
			}
		}
		Err(format!("PyroWave shared library was not found ({})", errors.join("; ")))
	}
}

fn check(code: ResultCode, operation: &str) -> Result<(), String> {
	if code == SUCCESS {
		Ok(())
	} else {
		Err(format!("{operation} failed with PyroWave result {code}"))
	}
}

// Result codes of the pinned `pyrowave.h` used for failure classification.
const ERROR_GENERIC: ResultCode = -1;
const ERROR_NO_VULKAN: ResultCode = -5;
const ERROR_NOT_IMPLEMENTED: ResultCode = -6;

/// Classify a failed PyroWave call made while encoding one frame.
///
/// `source` is the caller's view of the source buffer when the call fails
/// with anything but `ERROR_GENERIC`. It relies on the completion contract of
/// the vendored library ([`SOURCE_PATCHES`], documented in `pyrowave.h`):
/// a failed scaled encode has flushed and waited for any scaler pass it
/// queued, so no source read is outstanding, and the readback calls check
/// their fence wait. `ERROR_GENERIC` from the encode or the first wait means
/// that completion of queued GPU work could not be established (device loss):
/// the source may still be read, so it is never released for reuse, and the
/// stream stops. A missing device or API is terminal too; per-frame argument,
/// handle and memory failures drop the frame and are escalated by the
/// pipeline's policy if they persist.
fn frame_failure(stage: EncodeStage, code: ResultCode, source: SourceAccess, operation: &str) -> EncodeFailure {
	let (recovery, source) = match (stage, code) {
		(EncodeStage::Submit | EncodeStage::Wait, ERROR_GENERIC) => (Recovery::Terminal, SourceAccess::Unknown),
		(_, ERROR_NO_VULKAN | ERROR_NOT_IMPLEMENTED) => (Recovery::Terminal, source),
		(EncodeStage::Readback, ERROR_GENERIC) => (Recovery::Terminal, source),
		_ => (Recovery::DropFrame, source),
	};
	EncodeFailure::new(
		stage,
		recovery,
		source,
		format!("{operation} failed with PyroWave result {code}"),
	)
}

fn check_frame(
	code: ResultCode,
	stage: EncodeStage,
	source: SourceAccess,
	operation: &str,
) -> Result<(), EncodeFailure> {
	if code == SUCCESS {
		Ok(())
	} else {
		Err(frame_failure(stage, code, source, operation))
	}
}

struct Device {
	api: Rc<Api>,
	handle: DeviceHandle,
	name: String,
}

impl Device {
	fn for_video_context(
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
		// A compute preference holds HIGH priority when it was granted (without
		// CAP_SYS_NICE, RADV refuses it and the device falls back to MEDIUM).
		let (selected, result) = select_queue(mode, |flags| unsafe { (api.set_queue_type)(handle, flags) });
		if log_selection {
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
			tracing::info!(requested_mode = ?mode, queue_preference = ?selected, dedicated_compute_available = dedicated, selection_result = result, requested_priority = ?requested_priority, global_priority = ?actual_priority, "PyroWave queue selection (library falls back to graphics when compute is unavailable)");
		}
		Ok(Rc::new(Self {
			api,
			handle,
			name: device_name,
		}))
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		// SAFETY: children retain Rc<Device>, so this runs after all children.
		unsafe { (self.api.destroy_device)(self.handle) };
	}
}

struct ImportedImage {
	device: Rc<Device>,
	handle: ImageHandle,
	identity_fd: std::os::fd::OwnedFd,
	width: u32,
	height: u32,
	format: vk::Format,
	modifier: u64,
	layouts: Vec<(u32, u32)>,
}

/// A DMA-BUF to import: a frame's source or a late-composition layer. The
/// borrowed descriptors stay open for the borrow (owned by the frame).
struct DmabufDesc<'a> {
	planes: [(std::os::fd::BorrowedFd<'a>, u32, u32); 4],
	plane_count: usize,
	width: u32,
	height: u32,
	fourcc: u32,
	modifier: u64,
}

impl<'a> DmabufDesc<'a> {
	fn planes(&self) -> &[(std::os::fd::BorrowedFd<'a>, u32, u32)] {
		&self.planes[..self.plane_count]
	}

	fn from_frame(frame: &'a ExportedFrame) -> Option<Self> {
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

	fn from_dmabuf(dmabuf: &'a smithay::backend::allocator::dmabuf::Dmabuf) -> Option<Self> {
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

impl ImportedImage {
	fn matches(&self, desc: &DmabufDesc<'_>, format: vk::Format) -> bool {
		self.width == desc.width
			&& self.height == desc.height
			&& self.format == format
			&& self.modifier == desc.modifier
			&& self
				.layouts
				.iter()
				.copied()
				.eq(desc.planes().iter().map(|&(_, offset, stride)| (offset, stride)))
			&& desc
				.planes()
				.first()
				.is_some_and(|&(fd, _, _)| same_buffer(self.identity_fd.as_fd(), fd))
	}
}

impl Drop for ImportedImage {
	fn drop(&mut self) {
		// SAFETY: the image handle is owned by this wrapper and the encoder call
		// which referenced it has completed before cache eviction can occur.
		unsafe { (self.device.api.destroy_image)(self.handle) };
	}
}

/// PyroWave waits for each encode before the next import, so expired images
/// can be released immediately. Keep active swapchain buffers warm, but do not
/// pin every fd ever seen across buffer churn or swapchain recreation.
struct ImageCache<T> {
	entries: HashMap<RawFd, (T, Instant)>,
	calls_since_sweep: u32,
	stats: ImportCacheStats,
}

impl<T> ImageCache<T> {
	const TTL: Duration = Duration::from_secs(2);
	const SWEEP_INTERVAL: u32 = 60;

	fn new() -> Self {
		Self {
			entries: HashMap::new(),
			calls_since_sweep: 0,
			stats: ImportCacheStats::default(),
		}
	}

	fn get(&mut self, fd: RawFd, now: Instant) -> Option<&T> {
		self.calls_since_sweep += 1;
		if self.calls_since_sweep >= Self::SWEEP_INTERVAL {
			self.calls_since_sweep = 0;
			let before = self.entries.len();
			self.entries
				.retain(|_, (_, used)| now.saturating_duration_since(*used) <= Self::TTL);
			self.stats.evict += (before - self.entries.len()) as u64;
		}
		self.entries.get_mut(&fd).map(|(image, used)| {
			*used = now;
			&*image
		})
	}

	fn insert(&mut self, fd: RawFd, image: T, now: Instant) {
		self.entries.insert(fd, (image, now));
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MappedBufferIdentity {
	bitstream_ptr: usize,
	bitstream_size: usize,
	meta_ptr: usize,
	meta_size: usize,
}

#[derive(Clone, Copy)]
struct LastMappedState {
	hdr: bool,
	narrow_range: bool,
	import: Duration,
	submit: Duration,
	encode_wait: Duration,
	buffers: MappedBufferIdentity,
}

/// Keep or discard the replay snapshot after a failed C encode call.
///
/// PyroWave's C encoder never submits GPU work or resets `queued_fence` on an
/// error return; the only pre-submit mutation that can invalidate the previous
/// completed readback is `pyrowave_encoder_prepare_encode_buffers` replacing
/// `queued_bitstream` (or `queued_meta`) when the frame budget grows, which
/// either leaves the handle null (`probe` returns `None`) or allocates a
/// strictly larger buffer (changing [`MappedBufferIdentity`]). Earlier failures
/// such as overlay image allocation leave the mapped buffers untouched, so
/// frame replay stays valid.
fn reconcile_last_mapped_after_submit_error(
	last_mapped: &mut Option<LastMappedState>,
	probe: impl FnOnce() -> Option<MappedBufferIdentity>,
) {
	if let Some(prev) = *last_mapped
		&& probe() != Some(prev.buffers)
	{
		*last_mapped = None;
	}
}

pub(crate) struct PyroWaveEncoder {
	device: Rc<Device>,
	handle: EncoderHandle,
	format: NegotiatedVideoFormat,
	visible_width: u32,
	visible_height: u32,
	maximum_frame_bytes: usize,
	images: ImageCache<ImportedImage>,
	consecutive_near_limit_frames: u32,
	last_limit_warning: Option<std::time::Instant>,
	scaling_logged: bool,
	transfer_logged: bool,
	/// See [`PyroWaveEncoder::set_sdr_content_as_sdr`].
	sdr_content_as_sdr: bool,
	/// Metadata and buffer identity for replaying the last completed mapped frame.
	last_mapped: Option<LastMappedState>,
}

/// Whether a frame of `color_space` is encoded as HDR10 in a stream whose
/// negotiated format is `format_hdr`. With `sdr_content_as_sdr`, SDR frames
/// of an HDR10 stream are encoded as 10-bit SDR instead (sRGB transfer,
/// BT.709 primaries and matrix), as the conventional codecs do; otherwise
/// PyroWave maps them into HDR10.
pub(crate) fn encodes_as_hdr(format_hdr: bool, sdr_content_as_sdr: bool, color_space: FrameColorSpace) -> bool {
	format_hdr && (!sdr_content_as_sdr || color_space.is_hdr())
}

impl PyroWaveEncoder {
	pub(crate) fn is_available(
		context: &VideoContext,
		chroma: ChromaFormat,
		bit_depth: BitDepth,
	) -> Result<(), String> {
		let intermediate = match bit_depth {
			BitDepth::Eight => vk::Format::R8_UNORM,
			BitDepth::Ten => vk::Format::R16_UNORM,
		};
		// SAFETY: the VideoContext owns both handles for the duration of the call.
		let properties = unsafe {
			context
				.instance()
				.get_physical_device_format_properties(context.physical_device(), intermediate)
		};
		let required = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::STORAGE_IMAGE;
		if !properties.optimal_tiling_features.contains(required) {
			return Err(format!(
				"{intermediate:?} lacks sampled/storage optimal-tiling support required by the PyroWave scaler"
			));
		}
		let api = Api::load()?;
		let device = Device::for_video_context(api, context, PyroWaveQueueMode::Auto, false)?;
		let info = EncoderCreateInfo {
			device: device.handle,
			width: 128,
			height: 128,
			chroma: match chroma {
				ChromaFormat::Yuv420 => 0,
				ChromaFormat::Yuv444 => 1,
			},
		};
		let mut encoder = ptr::null_mut();
		// SAFETY: input and out-pointer are valid for the call.
		check(
			unsafe { (device.api.create_encoder)(&info, &mut encoder) },
			"creating a probe encoder",
		)?;
		if encoder.is_null() {
			return Err("PyroWave returned a null probe encoder".to_string());
		}
		// SAFETY: this is the only owner and no encode is pending.
		unsafe { (device.api.destroy_encoder)(encoder) };
		Ok(())
	}

	pub(crate) fn new(
		context: &VideoContext,
		format: NegotiatedVideoFormat,
		width: u32,
		height: u32,
		bitrate: usize,
		fps: u32,
		queue_mode: PyroWaveQueueMode,
	) -> Result<Self, String> {
		let maximum_frame_bytes = wire_v1_frame_budget(bitrate, fps).ok_or_else(|| {
			let bytes = bitrate
				.checked_div((fps as usize).saturating_mul(8))
				.unwrap_or_default()
				& !3;
			format!("PyroWave frame budget {bytes} is outside the wire-v1 range (1 KiB to 3 MiB)")
		})?;
		let api = Api::load()?;
		let device = Device::for_video_context(api, context, queue_mode, true)?;
		let info = EncoderCreateInfo {
			device: device.handle,
			width: i32::try_from(width).map_err(|_| "PyroWave width exceeds i32")?,
			height: i32::try_from(height).map_err(|_| "PyroWave height exceeds i32")?,
			chroma: match format.chroma {
				ChromaFormat::Yuv420 => 0,
				ChromaFormat::Yuv444 => 1,
			},
		};
		let mut handle = ptr::null_mut();
		// SAFETY: device and pointers are live for the call; Drop owns the result.
		check(
			unsafe { (device.api.create_encoder)(&info, &mut handle) },
			"creating the PyroWave encoder",
		)?;
		if handle.is_null() {
			return Err("PyroWave returned a null encoder".to_string());
		}
		let metadata = ColorMetadata {
			color_primaries: u32::from(format.primaries == ColorPrimaries::Bt2020),
			transfer_function: u32::from(format.transfer == TransferFunction::Pq),
			ycbcr_transform: u32::from(format.matrix == MatrixCoefficients::Bt2020Ncl),
			ycbcr_range: u32::from(format.range == ColorRange::Limited),
			chroma_siting: 0,
		};
		// The negotiated format is immutable for the encoder lifetime, so set its
		// bitstream metadata once before the first submission.
		if let Err(error) = check(
			unsafe { (device.api.set_color_metadata)(handle, &metadata) },
			"setting PyroWave color metadata",
		) {
			// SAFETY: the handle was created above and no encode is pending.
			unsafe { (device.api.destroy_encoder)(handle) };
			return Err(error);
		}
		Ok(Self {
			device,
			handle,
			format,
			visible_width: width,
			visible_height: height,
			maximum_frame_bytes,
			images: ImageCache::new(),
			consecutive_near_limit_frames: 0,
			last_limit_warning: None,
			scaling_logged: false,
			transfer_logged: false,
			sdr_content_as_sdr: false,
			last_mapped: None,
		})
	}

	/// Import (or reuse) the frame's source. Nothing reading the source is
	/// submitted here, so every failure leaves it unreferenced by the GPU.
	fn import(&mut self, desc: &DmabufDesc<'_>) -> Result<ImageView, EncodeFailure> {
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
		let source_fd = first_fd;
		let format = drm_fourcc_to_vk(desc.fourcc).map_err(rejected)?;
		let fd = source_fd.as_raw_fd();
		let now = Instant::now();
		let reuse = self
			.images
			.get(fd, now)
			.is_some_and(|image| image.matches(desc, format));
		if reuse {
			self.images.stats.hit += 1;
		} else {
			self.images.stats.miss += 1;
			if self.images.entries.remove(&fd).is_some() {
				self.images.stats.recreate += 1;
			}
			let identity_fd = source_fd
				.try_clone_to_owned()
				.map_err(|e| rejected(format!("duplicating DMA-BUF identity fd: {e}")))?;
			let imported_fd = source_fd
				.try_clone_to_owned()
				.map_err(|e| rejected(format!("duplicating DMA-BUF import fd: {e}")))?
				.into_raw_fd();
			let plane_layouts: Vec<vk::SubresourceLayout> = desc
				.planes()
				.iter()
				.map(|&(_, offset, stride)| {
					vk::SubresourceLayout::default()
						.offset(offset as u64)
						.row_pitch(stride as u64)
				})
				.collect();
			let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
				.drm_format_modifier(desc.modifier)
				.plane_layouts(&plane_layouts);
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
			let info = ImageCreateInfo {
				device: self.device.handle,
				external_handle: imported_fd as usize,
				handle_type: vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
				// The C call consumes this structure synchronously.
				image_create_info: (&vk_info as *const vk::ImageCreateInfo<'_>).cast(),
			};
			let mut handle = ptr::null_mut();
			// SAFETY: the entire pNext chain and plane layout slice remain alive for
			// the call. On success PyroWave owns imported_fd.
			let result = unsafe { (self.device.api.create_image)(&info, &mut handle) };
			if result != SUCCESS {
				// SAFETY: the API only takes handle ownership on successful import.
				unsafe { libc::close(imported_fd) };
				check_frame(
					result,
					EncodeStage::Import,
					SourceAccess::NotSubmitted,
					"importing compositor DMA-BUF into PyroWave",
				)?;
			}
			if handle.is_null() {
				return Err(rejected("PyroWave returned a null imported image".to_string()));
			}
			self.images.insert(
				fd,
				ImportedImage {
					device: Rc::clone(&self.device),
					handle,
					identity_fd,
					width: desc.width,
					height: desc.height,
					format,
					modifier: desc.modifier,
					layouts: desc
						.planes()
						.iter()
						.map(|&(_, offset, stride)| (offset, stride))
						.collect(),
				},
				now,
			);
		}
		let (image, _) = self.images.entries.get(&fd).expect("inserted or reused PyroWave image");
		let mut view = ImageView::default();
		// SAFETY: the cached image and output pointer are valid. SAMPLED usage
		// matches the imported VkImageCreateInfo.
		check_frame(
			unsafe {
				(self.device.api.get_image_view)(
					image.handle,
					vk::ImageAspectFlags::COLOR,
					vk::ImageUsageFlags::SAMPLED,
					&mut view,
				)
			},
			EncodeStage::Import,
			SourceAccess::NotSubmitted,
			"creating the PyroWave DMA-BUF image view",
		)?;
		Ok(view)
	}

	/// Encode SDR frames of an HDR10 stream as 10-bit SDR: the sRGB samples
	/// are kept, with the BT.709 matrix, and the sequence header says so.
	///
	/// Only for a record client that presents by the control stream's HDR
	/// mode (Nightjar, after the Rubylight host; see
	/// `pyrowave_protocol::record_client_follows_hdr_mode`): it converts the
	/// planes by that mode rather than by the sequence header, and HDR-off
	/// shows them on an sRGB surface. Mapped into HDR10 instead, SDR white
	/// sits at the 203-nit reference white and looks dim beside the device's
	/// SDR brightness. Pyrolight reads the sequence header and keeps HDR10.
	pub(crate) fn set_sdr_content_as_sdr(&mut self, enabled: bool) {
		self.sdr_content_as_sdr = enabled;
	}

	/// Whether `color_space` frames are encoded as HDR10 by this encoder.
	pub(crate) fn encodes_as_hdr(&self, color_space: FrameColorSpace) -> bool {
		encodes_as_hdr(self.format.hdr, self.sdr_content_as_sdr, color_space)
	}

	/// Inspect the currently mapped readback buffer pointers and sizes without
	/// decoding frame metadata. Callers only invoke this when a prior frame has
	/// already completed and no new submission is in flight, so `queued_fence`
	/// is already signaled and C returns without blocking.
	fn probe_mapped_buffers(device: &Device, handle: EncoderHandle) -> Option<MappedBufferIdentity> {
		let mut bitstream_ptr: *const c_void = ptr::null();
		let mut bitstream_size: usize = 0;
		let mut meta_ptr: *const c_void = ptr::null();
		let mut meta_size: usize = 0;
		// SAFETY: out pointers are valid for the call; no GPU encode is in flight.
		let result = unsafe {
			(device.api.get_mapped_raw_bitstream)(
				handle,
				&mut bitstream_ptr,
				&mut bitstream_size,
				&mut meta_ptr,
				&mut meta_size,
			)
		};
		if result != SUCCESS || bitstream_ptr.is_null() || meta_ptr.is_null() || bitstream_size == 0 || meta_size == 0 {
			return None;
		}
		Some(MappedBufferIdentity {
			bitstream_ptr: bitstream_ptr as usize,
			bitstream_size,
			meta_ptr: meta_ptr as usize,
			meta_size,
		})
	}

	/// Read the encoder's persistently mapped raw bitstream and metadata buffers
	/// after waiting on the queued frame fence. Takes individual fields so
	/// `encode_mapped` can update counters and `last_mapped` without re-scanning
	/// metadata.
	#[allow(clippy::too_many_arguments)]
	fn read_mapped_raw<'a>(
		device: &'a Device,
		handle: EncoderHandle,
		visible_width: u32,
		visible_height: u32,
		chroma: ChromaFormat,
		hdr: bool,
		narrow_range: bool,
		import: Duration,
		submit: Duration,
		encode_wait_start: Option<Instant>,
		fallback_encode_wait: Duration,
	) -> Result<(MappedPyroWaveFrame<'a>, MappedBufferIdentity), EncodeFailure> {
		let mut bitstream_ptr: *const c_void = ptr::null();
		let mut bitstream_size: usize = 0;
		let mut meta_ptr: *const c_void = ptr::null();
		let mut meta_size: usize = 0;
		// SAFETY: out pointers are valid for the call; PyroWave waits for the
		// frame's fence before returning pointers to its persistently mapped
		// readback buffers, which stay untouched while the encoder is borrowed.
		check_frame(
			unsafe {
				(device.api.get_mapped_raw_bitstream)(
					handle,
					&mut bitstream_ptr,
					&mut bitstream_size,
					&mut meta_ptr,
					&mut meta_size,
				)
			},
			EncodeStage::Wait,
			SourceAccess::Completed,
			"reading PyroWave mapped raw bitstream",
		)?;
		let encode_wait = encode_wait_start.map_or(fallback_encode_wait, |submitted| submitted.elapsed());
		let invalid = |msg: &str| {
			EncodeFailure::new(
				EncodeStage::Readback,
				Recovery::DropFrame,
				SourceAccess::Completed,
				msg.to_string(),
			)
		};
		if bitstream_ptr.is_null() || meta_ptr.is_null() || bitstream_size == 0 || meta_size == 0 {
			return Err(invalid("PyroWave returned null or empty mapped bitstream buffers"));
		}
		if !meta_size.is_multiple_of(std::mem::size_of::<RawBitstreamPacket>())
			|| !(meta_ptr as usize).is_multiple_of(std::mem::align_of::<RawBitstreamPacket>())
		{
			return Err(invalid("PyroWave mapped metadata buffer is misaligned or truncated"));
		}
		let identity = MappedBufferIdentity {
			bitstream_ptr: bitstream_ptr as usize,
			bitstream_size,
			meta_ptr: meta_ptr as usize,
			meta_size,
		};
		let meta_len = meta_size / std::mem::size_of::<RawBitstreamPacket>();
		// SAFETY: pointers were checked non-null and aligned; lengths come from
		// PyroWave's own host-mapped Vulkan buffers, which remain mapped and
		// immutable until the next encode submission (`&mut self`).
		let bitstream = unsafe { std::slice::from_raw_parts(bitstream_ptr.cast::<u8>(), bitstream_size) };
		let meta = unsafe { std::slice::from_raw_parts(meta_ptr.cast::<RawBitstreamPacket>(), meta_len) };
		let frame = MappedPyroWaveFrame::from_gpu_raw(
			visible_width,
			visible_height,
			chroma,
			hdr,
			narrow_range,
			meta,
			bitstream,
			import,
			submit,
			encode_wait,
		)
		.map_err(invalid)?;
		Ok((frame, identity))
	}

	/// Whether a valid completed frame is still resident in the encoder's
	/// mapped readback buffers and can be replayed via [`Self::last_mapped`].
	pub(crate) fn has_last_mapped(&self) -> bool {
		self.last_mapped.is_some()
	}

	/// Borrow the last successfully encoded frame directly from PyroWave's
	/// mapped readback buffers without retaining an extra CPU copy.
	pub(crate) fn last_mapped(&mut self) -> Option<MappedPyroWaveFrame<'_>> {
		let state = self.last_mapped?;
		let Ok((mapped, buffers)) = Self::read_mapped_raw(
			&self.device,
			self.handle,
			self.visible_width,
			self.visible_height,
			self.format.chroma,
			state.hdr,
			state.narrow_range,
			state.import,
			state.submit,
			None,
			state.encode_wait,
		) else {
			self.last_mapped = None;
			return None;
		};
		if buffers != state.buffers {
			self.last_mapped = None;
			return None;
		}
		Some(mapped)
	}

	/// Encode one frame and borrow its persistently mapped raw bitstream for
	/// single-copy packetization directly into network shard storage.
	///
	/// On every return, including errors, no submitted GPU work still reads the
	/// frame's source (see [`frame_failure`]); the returned failure states so.
	pub(crate) fn encode_mapped(&mut self, frame: &ExportedFrame) -> Result<MappedPyroWaveFrame<'_>, EncodeFailure> {
		let started = std::time::Instant::now();
		if !self.scaling_logged {
			if frame.width == self.visible_width && frame.height == self.visible_height {
				tracing::debug!(
					width = frame.width,
					height = frame.height,
					"PyroWave source matches the visible stream extent; spatial scaling is bypassed"
				);
			} else {
				tracing::warn!(
					source_width = frame.width,
					source_height = frame.height,
					visible_width = self.visible_width,
					visible_height = self.visible_height,
					"PyroWave is using its GPU scaler for a non-native source extent"
				);
			}
			self.scaling_logged = true;
		}
		let view = DmabufDesc::from_frame(frame)
			.ok_or_else(|| {
				EncodeFailure::new(
					EncodeStage::Import,
					Recovery::DropFrame,
					SourceAccess::NotSubmitted,
					"compositor exported a DMA-BUF without planes",
				)
			})
			.and_then(|desc| self.import(&desc))?;
		let imported = std::time::Instant::now();
		let input_color_space = match frame.color_space {
			FrameColorSpace::Srgb => vk::ColorSpaceKHR::SRGB_NONLINEAR,
			FrameColorSpace::Gamma22 | FrameColorSpace::Bt1886 => {
				// The pinned scaler decodes only sRGB, PQ and linear input.
				// The isolated compositor composes such surfaces, so only a
				// desktop capture (Mutter declares gamma 2.2) reaches here;
				// read as sRGB, near-black differs slightly from the source.
				if !self.transfer_logged {
					tracing::warn!(
						color_space = ?frame.color_space,
						"PyroWave reads this desktop's SDR transfer as sRGB; the darkest shades \
						 are slightly brighter than on the host. The conventional codecs convert it exactly."
					);
					self.transfer_logged = true;
				}
				vk::ColorSpaceKHR::SRGB_NONLINEAR
			},
			FrameColorSpace::Bt2020Pq => vk::ColorSpaceKHR::HDR10_ST2084_EXT,
			FrameColorSpace::ScrgbLinear => vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT,
		};
		let hdr = self.encodes_as_hdr(frame.color_space);
		let output_color_space = if hdr {
			vk::ColorSpaceKHR::HDR10_ST2084_EXT
		} else {
			vk::ColorSpaceKHR::SRGB_NONLINEAR
		};
		let ycbcr_range = match self.format.range {
			ColorRange::Full => vk::SamplerYcbcrRange::ITU_FULL,
			ColorRange::Limited => vk::SamplerYcbcrRange::ITU_NARROW,
		};
		// Mirror `vendor/pyrowave/pyrowave_c.cpp`: NV12 and P010 skip color conversion.
		let ycbcr_input = view.view_format == vk::Format::G8_B8R8_2PLANE_420_UNORM
			|| view.view_format == vk::Format::G16_B16R16_2PLANE_420_UNORM;
		let narrow_range = ycbcr_range == vk::SamplerYcbcrRange::ITU_NARROW && !ycbcr_input;
		let scaling = ScaledEncodeInfo {
			view,
			input_color_space,
			output_color_space,
			intermediate_plane_format: match self.format.bit_depth {
				BitDepth::Eight => vk::Format::R8_UNORM,
				BitDepth::Ten => vk::Format::R16_UNORM,
			},
			ycbcr_chroma_midpoint: match self.format.bit_depth {
				BitDepth::Eight => 128.0 / 255.0,
				BitDepth::Ten => 512.0 / 1023.0,
			},
			// Preserve exact texels at 1:1. For actual resizing, false selects
			// PyroWave's higher-quality scaler rather than forced bilinear sampling.
			force_linear_filtering: false,
			skip_dither: false,
			crop_rect: ptr::null(),
			// The scaler writes the negotiated range and stamps it in the
			// sequence header. Pyrolight always asks for full range; Moonlight
			// clients such as Nightjar default to limited and convert with
			// their own setting rather than the header, so it must be honored.
			ycbcr_range,
			ycbcr_range_bit_depth: u32::from(self.format.bit_depth.bits()),
		};
		let rate = RateControl {
			maximum_bitstream_size: self.maximum_frame_bytes,
		};
		// Late-composition layers, bottom to top. CPU texels are passed by
		// pointer (copied during the call); DMA-BUF layers go through the same
		// identity-checked import cache as frame sources.
		let mut pixels = [const { None::<Overlay> }; MAX_OVERLAYS];
		let mut layers = [const { None::<OverlayLayer> }; MAX_OVERLAYS];
		let mut layer_count = 0;
		for layer in frame.overlays() {
			let (pixel_ref, view, opaque) = match &layer.content {
				OverlayContent::Pixels(image) => {
					pixels[layer_count] = Some(Overlay {
						pixels: image.pixels.as_ptr().cast(),
						width: image.width,
						height: image.height,
						stride: image.width * 4,
						format: match image.format {
							OverlayFormat::Rgba8 => vk::Format::R8G8B8A8_UNORM,
							OverlayFormat::Bgra8 => vk::Format::B8G8R8A8_UNORM,
						},
						x: layer.x,
						y: layer.y,
						generation: image.generation,
					});
					(true, ImageView::default(), false)
				},
				OverlayContent::Dmabuf { dmabuf, opaque } => {
					let desc = DmabufDesc::from_dmabuf(dmabuf).ok_or_else(|| {
						EncodeFailure::new(
							EncodeStage::Import,
							Recovery::DropFrame,
							SourceAccess::NotSubmitted,
							"overlay DMA-BUF has no planes",
						)
					})?;
					(false, self.import(&desc)?, *opaque)
				},
			};
			layers[layer_count] = Some(OverlayLayer {
				pixels: if pixel_ref {
					pixels[layer_count]
						.as_ref()
						.map_or(ptr::null(), |p| p as *const Overlay)
				} else {
					ptr::null()
				},
				view,
				x: layer.x,
				y: layer.y,
				opacity: layer.opacity,
				opaque,
			});
			layer_count += 1;
		}
		let layers: [OverlayLayer; MAX_OVERLAYS] = layers.map(|layer| {
			layer.unwrap_or(OverlayLayer {
				pixels: ptr::null(),
				view: ImageView::default(),
				x: 0,
				y: 0,
				opacity: 0.0,
				opaque: false,
			})
		});
		// SAFETY: all referenced objects remain alive until read_mapped_raw
		// waits for this submission's fence below. External DMA-BUF images are
		// documented GENERAL. Overlay pixels are copied during the call.
		let submit_result = check_frame(
			unsafe {
				if layer_count == 0 {
					(self.device.api.encode_scaled)(self.handle, ptr::null(), ptr::null(), &scaling, &rate)
				} else {
					(self.device.api.encode_scaled_layers)(
						self.handle,
						ptr::null(),
						ptr::null(),
						&scaling,
						layers.as_ptr(),
						layer_count as u32,
						&rate,
					)
				}
			},
			EncodeStage::Submit,
			SourceAccess::NotSubmitted,
			"submitting the PyroWave GPU encode",
		);
		if let Err(err) = submit_result {
			reconcile_last_mapped_after_submit_error(&mut self.last_mapped, || {
				Self::probe_mapped_buffers(&self.device, self.handle)
			});
			return Err(err);
		}
		// Submission succeeded: the GPU will now overwrite the mapped readback
		// buffers, so invalidate the prior replay snapshot until readback finishes.
		self.last_mapped = None;
		let submitted = std::time::Instant::now();
		let import_dur = imported.duration_since(started);
		let submit_dur = submitted.duration_since(imported);
		let (mapped, buffers) = Self::read_mapped_raw(
			&self.device,
			self.handle,
			self.visible_width,
			self.visible_height,
			self.format.chroma,
			hdr,
			narrow_range,
			import_dur,
			submit_dur,
			Some(submitted),
			Duration::ZERO,
		)?;
		let total_bytes = mapped.total_bytes();
		let encode_wait = mapped.encode_wait;
		if total_bytes.saturating_mul(100) >= self.maximum_frame_bytes.saturating_mul(98) {
			self.consecutive_near_limit_frames = self.consecutive_near_limit_frames.saturating_add(1);
			if self.consecutive_near_limit_frames >= 30
				&& self
					.last_limit_warning
					.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(30))
			{
				tracing::warn!(
					encoded_bytes = total_bytes,
					maximum_frame_bytes = self.maximum_frame_bytes,
					"PyroWave frames repeatedly saturate the configured frame budget; image quality may be rate-limited"
				);
				self.last_limit_warning = Some(std::time::Instant::now());
			}
		} else {
			self.consecutive_near_limit_frames = 0;
		}
		self.last_mapped = Some(LastMappedState {
			hdr,
			narrow_range,
			import: import_dur,
			submit: submit_dur,
			encode_wait,
			buffers,
		});
		Ok(mapped)
	}

	/// Call only at a diagnostic boundary, after packetization completed GPU
	/// work. Granite resolves timestamps when recycling frame contexts; reports
	/// lag by that bounded depth and are averages over resolved contexts.
	pub(crate) fn report_gpu_timings(&mut self, encoded_fps: f64, delivered_fps: f64) {
		let mut stats = GpuTimings::default();
		unsafe {
			(self.device.api.report_performance)(
				self.device.handle,
				performance_callback,
				(&mut stats as *mut GpuTimings).cast(),
				true,
			);
		}
		let c = std::mem::take(&mut self.images.stats);
		tracing::info!(
			import_cache_hit = c.hit,
			import_cache_miss = c.miss,
			import_cache_recreate = c.recreate,
			import_cache_evict = c.evict,
			import_cache = self.images.entries.len(),
			"PyroWave DMA-BUF import summary"
		);
		let s = stats.stages;
		tracing::info!(dwt_gpu_ms = ?s[0], quant_gpu_ms = ?s[1], analyze_gpu_ms = ?s[2], resolve_gpu_ms = ?s[3], packing_gpu_ms = ?s[4], scaler_conversion_gpu_ms = ?s[5],
			readback_gpu_ms = ?stats.readback,
			pyrowave_stage_gpu_ms_per_encoded_frame = ?stats.total(),
            pyrowave_stage_gpu_ms_per_delivered_frame = ?stats.total().filter(|_| delivered_fps > 0.0).map(|ms| ms * encoded_fps / delivered_fps),
            estimated_stage_gpu_ms_per_delivered_second = ?stats.total().map(|ms| ms * encoded_fps),
			"PyroWave GPU timestamps (exclusive stage sum, excludes transfers; encode_wait is wall-clock latency)");
	}

	pub(crate) fn maximum_frame_bytes(&self) -> usize {
		self.maximum_frame_bytes
	}

	/// Retarget the per-frame budget for a live bitrate; the next encode uses
	/// it. PyroWave has no rate controller or references to carry over, so
	/// this is all a rate change is. Returns the accepted bitrate, which the
	/// budget's 4-byte alignment may lower slightly.
	pub(crate) fn set_bitrate(&mut self, bitrate: usize, fps: u32) -> Result<usize, String> {
		let bytes = wire_v1_frame_budget(bitrate, fps)
			.ok_or_else(|| format!("a {bitrate} bps PyroWave frame budget is outside 1 KiB to 3 MiB"))?;
		self.maximum_frame_bytes = bytes;
		Ok(bytes.saturating_mul(8).saturating_mul(fps as usize))
	}

	/// Drop every cached import, while no client receives frames. Imports
	/// otherwise expire only on later encodes, so a paused stream would keep the
	/// client's buffers (including a swapchain it replaced meanwhile) alive.
	/// Every encode has finished with its source when `encode` returns.
	pub(crate) fn release_imports(&mut self) {
		let released = self.images.entries.len();
		self.images.entries.clear();
		if released != 0 {
			tracing::debug!(released, "Released PyroWave DMA-BUF imports while paused");
		}
	}

	pub(crate) fn import_cache_len(&self) -> usize {
		self.images.entries.len()
	}

	pub(crate) fn device_name(&self) -> &str {
		&self.device.name
	}
}

impl Drop for PyroWaveEncoder {
	fn drop(&mut self) {
		// Images must be destroyed before their device, and the encoder before
		// the device. Clear imports first because C Drop order is explicit here.
		self.images.entries.clear();
		// SAFETY: this wrapper owns the encoder and packetization waited for the
		// last queued frame before returning it.
		unsafe { (self.device.api.destroy_encoder)(self.handle) };
	}
}

fn drm_fourcc_to_vk(fourcc: u32) -> Result<vk::Format, String> {
	crate::gpu::sampled_vk_format(fourcc)
		.ok_or_else(|| format!("unsupported compositor DRM fourcc 0x{fourcc:08x} for PyroWave"))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A portable install (`<prefix>/bin/pyroshine`, `<prefix>/lib/...`)
	/// started without its start script still loads its own library first.
	#[test]
	fn library_beside_the_executable_comes_first() {
		let prefix = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(prefix.path().join("bin")).unwrap();
		std::fs::create_dir_all(prefix.path().join("lib")).unwrap();
		let bundled = prefix.path().join("lib").join(LIBRARY_SONAME);
		std::fs::write(&bundled, b"").unwrap();
		let executable = prefix.path().join("bin").join("pyroshine");

		assert_eq!(
			library_candidates(None, Some(&executable)),
			vec![
				bundled,
				PathBuf::from(LIBRARY_SONAME),
				PathBuf::from("libpyrowave-shared.so")
			]
		);
	}

	#[test]
	fn missing_bundled_library_leaves_the_loader_search() {
		let prefix = tempfile::tempdir().unwrap();
		let executable = prefix.path().join("bin").join("pyroshine");

		assert_eq!(
			library_candidates(None, Some(&executable)),
			vec![PathBuf::from(LIBRARY_SONAME), PathBuf::from("libpyrowave-shared.so")]
		);
		assert_eq!(
			library_candidates(None, None),
			vec![PathBuf::from(LIBRARY_SONAME), PathBuf::from("libpyrowave-shared.so")]
		);
	}

	#[test]
	fn explicit_library_is_the_only_candidate() {
		let prefix = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(prefix.path().join("lib")).unwrap();
		std::fs::write(prefix.path().join("lib").join(LIBRARY_SONAME), b"").unwrap();
		let executable = prefix.path().join("bin").join("pyroshine");

		assert_eq!(
			library_candidates(Some("/custom/libpyrowave.so".into()), Some(&executable)),
			vec![PathBuf::from("/custom/libpyrowave.so")]
		);
	}

	/// Nightjar's HDR10 streams carry SDR frames as 10-bit sRGB SDR; other
	/// HDR10 streams (Pyrolight) and SDR streams are unchanged.
	#[test]
	fn only_record_framed_hdr_streams_carry_sdr_frames_as_sdr() {
		use FrameColorSpace::{Bt2020Pq, ScrgbLinear, Srgb};
		for color_space in [Srgb, Bt2020Pq, ScrgbLinear] {
			assert!(!encodes_as_hdr(false, false, color_space));
			assert!(!encodes_as_hdr(false, true, color_space));
			assert!(encodes_as_hdr(true, false, color_space));
		}
		assert!(!encodes_as_hdr(true, true, Srgb));
		assert!(encodes_as_hdr(true, true, Bt2020Pq));
		assert!(encodes_as_hdr(true, true, ScrgbLinear));
	}

	#[test]
	fn import_cache_soak_releases_old_resources_and_preserves_active_buffers() {
		use std::cell::Cell;
		struct Resource(Rc<Cell<usize>>, std::os::fd::OwnedFd);
		impl Drop for Resource {
			fn drop(&mut self) {
				self.0.set(self.0.get() - 1);
			}
		}
		let live = Rc::new(Cell::new(0));
		let resource = || {
			live.set(live.get() + 1);
			Resource(Rc::clone(&live), std::fs::File::open("/dev/null").unwrap().into())
		};
		let mut cache = ImageCache::new();
		let started = Instant::now();
		cache.insert(-1, resource(), started);
		let active_fd = cache.entries[&-1].0.1.as_raw_fd();
		// Simulate minutes of 120 FPS buffer churn without any wall-clock wait.
		for frame in 0..30_000 {
			let now = started + Duration::from_nanos(frame as u64 * 1_000_000_000 / 120);
			assert!(cache.get(-1, now).is_some());
			assert!(cache.get(frame, now).is_none());
			cache.insert(frame, resource(), now);
			assert!(cache.entries.len() <= 272, "cache grew with session duration");
			assert_eq!(live.get(), cache.entries.len());
			assert_eq!(cache.entries[&-1].0.1.as_raw_fd(), active_fd);
		}
		let now = started + Duration::from_secs(300);
		for _ in 0..ImageCache::<Resource>::SWEEP_INTERVAL {
			cache.get(-2, now);
		}
		assert!(cache.entries.is_empty());
		assert_eq!(live.get(), 0);
	}

	/// ARCH-001: classification of the pinned C API's result codes. A source
	/// is released only when no read of it can be outstanding; device/API loss
	/// and unestablished completion are terminal, per-frame failures drop the
	/// frame.
	#[test]
	fn frame_failures_follow_the_pinned_completion_contract() {
		use super::super::pipeline::failure::{EncodeStage, Recovery, SourceAccess};
		const INVALID_ARGUMENT: ResultCode = -2;
		const OUT_OF_HOST_MEMORY: ResultCode = -3;
		const OUT_OF_DEVICE_MEMORY: ResultCode = -4;
		const UNSUPPORTED_EXTERNAL_HANDLE: ResultCode = -7;
		const FAILED_EXTERNAL_HANDLE: ResultCode = -8;
		for code in [
			INVALID_ARGUMENT,
			UNSUPPORTED_EXTERNAL_HANDLE,
			FAILED_EXTERNAL_HANDLE,
			OUT_OF_DEVICE_MEMORY,
			ERROR_GENERIC,
		] {
			let failure = frame_failure(EncodeStage::Import, code, SourceAccess::NotSubmitted, "import");
			assert_eq!(failure.recovery, Recovery::DropFrame, "import result {code}");
			assert!(failure.releases_source());
		}
		for stage in [EncodeStage::Import, EncodeStage::Submit, EncodeStage::Wait] {
			for code in [ERROR_NO_VULKAN, ERROR_NOT_IMPLEMENTED] {
				assert_eq!(
					frame_failure(stage, code, SourceAccess::NotSubmitted, "call").recovery,
					Recovery::Terminal
				);
			}
		}
		// A scaled encode that fails after queuing its scaler pass waits for it
		// before returning a per-frame error, so the source is released.
		for code in [INVALID_ARGUMENT, OUT_OF_HOST_MEMORY, OUT_OF_DEVICE_MEMORY] {
			let failure = frame_failure(EncodeStage::Submit, code, SourceAccess::NotSubmitted, "encode");
			assert_eq!(failure.recovery, Recovery::DropFrame, "encode result {code}");
			assert!(failure.releases_source(), "encode result {code}");
		}
		// ERROR_GENERIC from the encode or the first wait: queued reads of the
		// source may still run.
		for (stage, source) in [
			(EncodeStage::Submit, SourceAccess::NotSubmitted),
			(EncodeStage::Wait, SourceAccess::Completed),
		] {
			let failure = frame_failure(stage, ERROR_GENERIC, source, "wait");
			assert_eq!(failure.recovery, Recovery::Terminal, "{stage:?}");
			assert_eq!(failure.source, SourceAccess::Unknown, "{stage:?}");
			assert!(!failure.releases_source(), "{stage:?}");
		}
		// Packetize runs after the wait above succeeded.
		let failure = frame_failure(
			EncodeStage::Readback,
			ERROR_GENERIC,
			SourceAccess::Completed,
			"packetize",
		);
		assert_eq!(failure.recovery, Recovery::Terminal);
		assert!(failure.releases_source());
		assert_eq!(
			frame_failure(
				EncodeStage::Readback,
				INVALID_ARGUMENT,
				SourceAccess::Completed,
				"packetize"
			)
			.recovery,
			Recovery::DropFrame
		);
		assert!(check_frame(SUCCESS, EncodeStage::Submit, SourceAccess::NotSubmitted, "ok").is_ok());
	}

	#[test]
	fn vendored_source_is_pinned() {
		assert_eq!(SOURCE_URL, "https://github.com/Themaister/pyrowave");
		assert_eq!(SOURCE_REVISION.len(), 40);
		assert!(SOURCE_REVISION.chars().all(|c| c.is_ascii_hexdigit()));
		assert_eq!(API_VERSION, (1, 1, 0));
		let base = include_str!("../../../../../vendor/pyrowave-patches/UPSTREAM");
		assert!(base.lines().any(|line| line == format!("commit {SOURCE_REVISION}")));
		let nix_dependency = include_str!("../../../../../nix/pyrowave.nix");
		assert!(nix_dependency.contains(SOURCE_URL));
		assert!(nix_dependency.contains(SOURCE_REVISION));
		assert!(nix_dependency.contains("../vendor/pyrowave"));
		// The API additions exist only in the vendored header.
		let header = include_str!("../../../../../vendor/pyrowave/pyrowave.h");
		assert!(header.contains("#define PYROWAVE_API_VERSION_MINOR 1"));
		assert!(header.contains("pyrowave_encoder_encode_gpu_scaled_layers"));
	}

	#[test]
	fn known_compositor_formats_map_without_cpu_conversion() {
		for fourcc in [0x34324241, 0x34325241, 0x30334241, 0x30335241, 0x48344241] {
			assert!(drm_fourcc_to_vk(fourcc).is_ok());
		}
	}

	#[test]
	fn mapped_frame_builds_exact_sequence_header_and_validates_block_bounds() {
		// Two non-zero blocks interleaved with an empty block.
		let mut bitstream = vec![0u8; 64];
		// Block 0 at word offset 2 (byte 8), 3 words (12 bytes), sequence = 5.
		let blk0_w0: u32 = 0x1234 | (3u32 << 16) | (5u32 << 28);
		let blk0_w1: u32 = 0x42;
		bitstream[8..12].copy_from_slice(&blk0_w0.to_le_bytes());
		bitstream[12..16].copy_from_slice(&blk0_w1.to_le_bytes());
		bitstream[16..20].copy_from_slice(&0xdead_beefu32.to_le_bytes());
		// Block 2 at word offset 7 (byte 28), 2 words (8 bytes).
		let blk2_w0: u32 = 0x5678 | (2u32 << 16) | (5u32 << 28);
		let blk2_w1: u32 = 0x11 | (2u32 << 8);
		bitstream[28..32].copy_from_slice(&blk2_w0.to_le_bytes());
		bitstream[32..36].copy_from_slice(&blk2_w1.to_le_bytes());

		let meta = [
			RawBitstreamPacket {
				offset_u32: 2,
				num_words: 3,
			},
			RawBitstreamPacket {
				offset_u32: 5,
				num_words: 0,
			},
			RawBitstreamPacket {
				offset_u32: 7,
				num_words: 2,
			},
		];
		let mapped = MappedPyroWaveFrame::from_raw(
			3840,
			2160,
			ChromaFormat::Yuv444,
			true,
			true,
			&meta,
			&bitstream,
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		assert_eq!(mapped.total_bytes(), 8 + 12 + 8);
		let w0 = u32::from_le_bytes(mapped.header()[0..4].try_into().unwrap());
		let w1 = u32::from_le_bytes(mapped.header()[4..8].try_into().unwrap());
		assert_eq!(w0 & 0x3fff, 3839);
		assert_eq!((w0 >> 14) & 0x3fff, 2159);
		assert_eq!((w0 >> 28) & 0x7, 5);
		assert_eq!(w0 >> 31, 1);
		assert_eq!(w1 & 0x00ff_ffff, 2);
		assert_eq!((w1 >> 24) & 0x3, 0);
		assert_eq!((w1 >> 26) & 1, 1); // 4:4:4
		assert_eq!((w1 >> 27) & 1, 1); // BT.2020 primaries
		assert_eq!((w1 >> 28) & 1, 1); // PQ transfer
		assert_eq!((w1 >> 29) & 1, 1); // BT.2020 matrix
		assert_eq!((w1 >> 30) & 1, 1); // narrow range
		assert_eq!((w1 >> 31) & 1, 0); // center siting
		let flat = mapped.to_vec();
		assert_eq!(flat.len(), 28);
		assert_eq!(&flat[..8], mapped.header());
		assert_eq!(&flat[8..20], &bitstream[8..20]);
		assert_eq!(&flat[20..28], &bitstream[28..36]);

		// Out-of-bounds block must be rejected.
		let bad_meta = [RawBitstreamPacket {
			offset_u32: 15,
			num_words: 3,
		}];
		assert!(
			MappedPyroWaveFrame::from_raw(
				3840,
				2160,
				ChromaFormat::Yuv420,
				false,
				false,
				&bad_meta,
				&bitstream,
				Duration::ZERO,
				Duration::ZERO,
				Duration::ZERO,
			)
			.is_err()
		);
	}

	#[test]
	fn from_gpu_raw_detects_contiguous_and_non_contiguous_bitstreams() {
		let mut bitstream = vec![0xabu8; 128];
		// Three blocks allocated in non-monotonic GPU atomicAdd order covering words [0..16) with no gaps.
		let placements = [(0usize, 12u32, 4u32), (1usize, 0u32, 8u32), (3usize, 8u32, 4u32)];
		for (block_idx, offset_u32, num_words) in placements {
			let byte_off = offset_u32 as usize * 4;
			let w0: u32 = 0x1111 | (num_words << 16) | (2u32 << 28);
			let w1: u32 = ((block_idx as u32) << 8) | 0x33;
			bitstream[byte_off..byte_off + 4].copy_from_slice(&w0.to_le_bytes());
			bitstream[byte_off + 4..byte_off + 8].copy_from_slice(&w1.to_le_bytes());
		}
		let meta = [
			RawBitstreamPacket {
				offset_u32: 12,
				num_words: 4,
			},
			RawBitstreamPacket {
				offset_u32: 0,
				num_words: 8,
			},
			RawBitstreamPacket {
				offset_u32: 8,
				num_words: 0,
			},
			RawBitstreamPacket {
				offset_u32: 8,
				num_words: 4,
			},
		];

		let gpu = MappedPyroWaveFrame::from_gpu_raw(
			3840,
			2160,
			ChromaFormat::Yuv420,
			true,
			false,
			&meta,
			&bitstream,
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		assert_eq!(gpu.total_bytes(), 8 + 16 * 4);
		assert_eq!(gpu.contiguous_payload(), Some(&bitstream[..16 * 4]));

		let non_gpu = MappedPyroWaveFrame::from_raw(
			3840,
			2160,
			ChromaFormat::Yuv420,
			true,
			false,
			&meta,
			&bitstream,
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		assert_eq!(non_gpu.contiguous_payload(), None);

		// A gap between blocks disables the contiguous payload fast path.
		let gapped_meta = [
			RawBitstreamPacket {
				offset_u32: 0,
				num_words: 4,
			},
			RawBitstreamPacket {
				offset_u32: 6,
				num_words: 4,
			},
		];
		let gapped = MappedPyroWaveFrame::from_gpu_raw(
			3840,
			2160,
			ChromaFormat::Yuv420,
			true,
			false,
			&gapped_meta,
			&bitstream,
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		assert_eq!(gapped.contiguous_payload(), None);

		// A blank GPU frame has a 0-byte contiguous payload.
		let blank_meta = [RawBitstreamPacket {
			offset_u32: 0,
			num_words: 0,
		}];
		let blank = MappedPyroWaveFrame::from_gpu_raw(
			1920,
			1080,
			ChromaFormat::Yuv420,
			false,
			false,
			&blank_meta,
			&bitstream,
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		assert_eq!(blank.contiguous_payload(), Some(&bitstream[..0]));
	}

	#[test]
	fn wire_v1_budget_matches_the_client_protocol() {
		assert_eq!(wire_v1_frame_budget(200_000_000, 60), Some(416_664));
		assert_eq!(wire_v1_frame_budget(1_000_000_000, 120), Some(1_041_664));
		assert_eq!(wire_v1_frame_budget(2_000_000_000, 120), Some(2_083_332));
		assert_eq!(wire_v1_frame_budget(2_000_000_000, 60), None);
		assert_eq!(wire_v1_frame_budget(200_000_000, 0), None);
	}

	#[test]
	fn quality_reference_preserves_bytes_per_frame_across_fps() {
		assert_eq!(
			quality_reference_frame_bytes(3840, 2160, ChromaFormat::Yuv420, BitDepth::Eight),
			400_000
		);
		assert_eq!(
			quality_reference_frame_bytes(1920, 1080, ChromaFormat::Yuv420, BitDepth::Eight),
			100_000
		);
		assert_eq!(
			quality_reference_frame_bytes(3840, 2160, ChromaFormat::Yuv444, BitDepth::Eight),
			480_000
		);
		assert_eq!(
			quality_reference_frame_bytes(3840, 2160, ChromaFormat::Yuv420, BitDepth::Ten),
			480_000
		);
	}

	/// Ignored by default so an ordinary run reports it as not executed rather
	/// than as a vacuous pass. When selected with `--ignored`, a missing opt-in
	/// is a failure: the check must actually load the library under test.
	#[test]
	#[ignore = "needs the pinned PyroWave build: MOONSHINE_TEST_PYROWAVE=1 MOONSHINE_PYROWAVE_LIBRARY=<lib>"]
	fn ffi_loads_pinned_api() {
		assert!(
			std::env::var_os("MOONSHINE_TEST_PYROWAVE").is_some(),
			"set MOONSHINE_TEST_PYROWAVE=1 to run the pinned PyroWave FFI check"
		);
		let library = std::env::var_os("MOONSHINE_PYROWAVE_LIBRARY")
			.expect("set MOONSHINE_PYROWAVE_LIBRARY to the pinned library under test");
		Api::load().expect("the packaged authoritative PyroWave library must expose the pinned ABI");
		eprintln!("pyrowave-ffi: loaded {}", std::path::Path::new(&library).display());
	}

	/// Compositor capture buffers must import into PyroWave and the
	/// conventional pipeline: every modifier `gpu::ImportableModifiers` lists
	/// for the SDR render formats, and the compositor's own allocation request
	/// (EGL render modifiers filtered to that set). NVIDIA's EGL also offers
	/// compressed block-linear modifiers Vulkan cannot import; requesting
	/// those made every PyroWave import fail on an RTX 3080.
	/// `MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1 MOONSHINE_PYROWAVE_LIBRARY=<lib> cargo test -p moonshine-core pyrowave_imports_compositor -- --ignored --nocapture`
	#[test]
	#[ignore = "needs a GPU and the pinned PyroWave build: MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1"]
	fn pyrowave_imports_compositor_dmabufs_on_gpu() {
		use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
		use crate::session::stream::video::{ColorRange, NegotiatedVideoFormat, VideoCodec};
		use ash::vk::TaggedStructure;
		use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
		use smithay::backend::allocator::{Allocator, Fourcc, Modifier};
		use std::sync::Arc;
		use std::sync::atomic::AtomicBool;

		for variable in [
			"MOONSHINE_TEST_GPU",
			"MOONSHINE_TEST_PYROWAVE",
			"MOONSHINE_PYROWAVE_LIBRARY",
		] {
			assert!(std::env::var_os(variable).is_some(), "set {variable}");
		}
		const SIZE: u32 = 256;
		let node = crate::healthcheck::find_render_node(&None).unwrap();
		let file = std::fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
		let context = crate::gpu::capture_context(&file).unwrap();
		let mut allocator = GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING);
		let fd_props = ash::khr::external_memory_fd::Device::load(context.instance(), context.device());
		let conventional = crate::session::stream::video::pipeline::dmabuf::DmaBufImporter::new(context.clone());
		let mut encoder = PyroWaveEncoder::new(
			&context,
			NegotiatedVideoFormat::sdr(
				VideoCodec::PyroWave,
				ChromaFormat::Yuv420,
				BitDepth::Eight,
				ColorRange::Full,
			),
			SIZE,
			SIZE,
			50_000_000,
			60,
			PyroWaveQueueMode::Auto,
		)
		.unwrap();

		let importable = crate::gpu::ImportableModifiers::query(&context);
		// The compositor's capture buffers: the modifiers its EGL renderer
		// advertises for the format that Vulkan imports, in one request.
		let egl_formats = {
			use smithay::backend::egl::{EGLContext, EGLDisplay};
			let fd = std::fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
			// SAFETY: the display owns its GBM device; both live for this block.
			let display = unsafe { EGLDisplay::new(GbmDevice::new(fd).unwrap()) }.unwrap();
			EGLContext::new(&display).unwrap().dmabuf_render_formats().clone()
		};
		let compositor_modifiers = |fourcc: Fourcc| -> Vec<Modifier> {
			egl_formats
				.iter()
				.filter(|f| f.code == fourcc && importable.contains(fourcc as u32, u64::from(f.modifier)))
				.map(|f| f.modifier)
				.collect()
		};

		let mut failures = Vec::new();
		let mut checked = 0;
		for (fourcc, vk_format) in [
			(Fourcc::Abgr8888, vk::Format::R8G8B8A8_UNORM),
			(Fourcc::Xrgb8888, vk::Format::B8G8R8A8_UNORM),
		] {
			// Every modifier Vulkan can sample this format with, as the
			// compositor's renderer advertises them.
			let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
			let mut properties = vk::FormatProperties2::default().push(&mut list);
			// SAFETY: plain physical-device queries with a correctly sized array.
			unsafe {
				context.instance().get_physical_device_format_properties2(
					context.physical_device(),
					vk_format,
					&mut properties,
				)
			};
			let mut modifiers =
				vec![vk::DrmFormatModifierPropertiesEXT::default(); list.drm_format_modifier_count as usize];
			let mut list =
				vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut modifiers);
			let mut properties = vk::FormatProperties2::default().push(&mut list);
			// SAFETY: as above.
			unsafe {
				context.instance().get_physical_device_format_properties2(
					context.physical_device(),
					vk_format,
					&mut properties,
				)
			};
			let sampled: Vec<Modifier> = modifiers
				.iter()
				.filter(|m| importable.contains(fourcc as u32, m.drm_format_modifier))
				.map(|m| Modifier::from(m.drm_format_modifier))
				.collect();
			let compositor = compositor_modifiers(fourcc);
			eprintln!(
				"{fourcc:?}: compositor modifiers {:x?}",
				compositor.iter().map(|m| u64::from(*m)).collect::<Vec<_>>()
			);
			if compositor.is_empty() {
				failures.push(format!("{fourcc:?}: no EGL render modifier is importable"));
			}
			let requests = sampled
				.into_iter()
				.map(|modifier| (vec![modifier], false))
				.chain((!compositor.is_empty()).then_some((compositor, true)));
			for (request, is_compositor) in requests {
				let Ok(buffer) = allocator.create_buffer(SIZE, SIZE, fourcc, &request) else {
					if is_compositor {
						failures.push(format!(
							"{fourcc:?}: GBM cannot allocate the compositor request {request:?}"
						));
					}
					eprintln!("{fourcc:?} {request:?}: GBM cannot allocate; skipped");
					continue;
				};
				let dmabuf = smithay::backend::allocator::dmabuf::AsDmabuf::export(&buffer).unwrap();
				let frame = ExportedFrame::from_dmabuf(
					&dmabuf,
					0,
					Arc::new(AtomicBool::new(false)),
					FrameColorSpace::Srgb,
					None,
				);
				if !is_compositor && request.len() == 1 && frame.modifier != u64::from(request[0]) {
					// NVIDIA's GBM answers a linear-only request with an implicit
					// modifier. Explicit single-modifier probes can be skipped;
					// the compositor request must allocate an importable buffer.
					eprintln!(
						"{fourcc:?} {request:?}: GBM substituted modifier {:#018x}; skipped",
						frame.modifier
					);
					continue;
				}
				if !importable.contains(fourcc as u32, frame.modifier) {
					failures.push(format!(
						"{fourcc:?} {request:?}: GBM substituted unsupported modifier {:#018x}",
						frame.modifier
					));
					continue;
				}
				let desc = DmabufDesc::from_frame(&frame).unwrap();
				let mut fd_memory = vk::MemoryFdPropertiesKHR::default();
				// SAFETY: the fd is open for the frame's lifetime.
				unsafe {
					fd_props.get_memory_fd_properties(
						vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
						desc.planes()[0].0.as_raw_fd(),
						&mut fd_memory,
					)
				}
				.unwrap();
				checked += 1;
				let result = encoder.import(&desc).map(|_| ());
				let planes: Vec<_> = frame
					.planes()
					.map(|plane| crate::session::stream::video::pipeline::dmabuf::DmaBufPlane {
						fd: plane.fd.as_raw_fd(),
						offset: plane.offset,
						stride: plane.stride,
						modifier: frame.modifier,
					})
					.collect();
				let conventional_result = conventional.import(SIZE, SIZE, vk_format, &planes).map(|_| ());
				let line = format!(
					"{fourcc:?} {} -> modifier {:#018x}: fd memory types {:#x}: conventional {}, PyroWave {}",
					if is_compositor {
						"compositor request"
					} else {
						"single request"
					},
					frame.modifier,
					fd_memory.memory_type_bits,
					match &conventional_result {
						Ok(()) => "imported".to_string(),
						Err(e) => format!("FAILED {e}"),
					},
					match &result {
						Ok(()) => "imported".to_string(),
						Err(e) => format!("FAILED {}", e.message),
					}
				);
				eprintln!("{line}");
				if result.is_err() || conventional_result.is_err() {
					failures.push(line);
				}
				// Release the import before its buffer goes away.
				encoder.images.entries.clear();
			}
		}
		assert!(checked > 0, "no compositor format could be allocated");
		assert!(failures.is_empty(), "Compositor imports failed: {failures:#?}");
	}
	#[test]
	fn queue_config_defaults_to_graphics_and_compute_is_explicit() {
		let default_config = toml::from_str::<super::super::VideoStreamConfig>("").unwrap();
		assert_eq!(default_config.pyrowave_queue.flags(), vk::QueueFlags::GRAPHICS);
		for (mode, expected) in [
			("auto", vk::QueueFlags::GRAPHICS),
			("graphics", vk::QueueFlags::GRAPHICS),
			("compute", vk::QueueFlags::COMPUTE),
		] {
			let config =
				toml::from_str::<super::super::VideoStreamConfig>(&format!("pyrowave_queue = '{mode}'")).unwrap();
			assert_eq!(config.pyrowave_queue.flags(), expected);
		}
		assert!(toml::from_str::<super::super::VideoStreamConfig>("pyrowave_queue = 'high'").is_err());
	}
	#[test]
	fn gpu_report_ignores_cpu_and_memory_and_requires_all_stages() {
		let mut timings = GpuTimings::default();
		for msg in [
			"submit: 100.000 ms per frame",
			"Memory Heap 0 (DEVICE): MaxSize 12.0 MiB",
			"DWT: NaN ms per frame",
			"DWT: -1 ms per frame",
		] {
			timings.record(msg);
		}
		assert!(timings.total().is_none());
		for tag in ["DWT", "Analyze", "Resolve", "Packing"] {
			timings.record(&format!("{tag}: 0.100 ms per frame"));
		}
		assert!(
			(timings.total().unwrap() - 0.4).abs() < 1e-9,
			"fused encoder omits separate Quant and scale stages"
		);
		for tag in ["Quant", "scale"] {
			timings.record(&format!("{tag}: 0.100 ms per frame"));
		}
		assert!((timings.total().unwrap() - 0.6).abs() < 1e-9);
		assert!(timings.readback.is_none(), "older libraries do not time the readback");
		timings.record("Readback: 0.250 ms per frame");
		assert_eq!(timings.readback, Some(0.25));
		assert!(
			(timings.total().unwrap() - 0.6).abs() < 1e-9,
			"readback stays out of the shader-stage sum"
		);
	}
}

#[cfg(test)]
mod queue_fallback_tests {
	use super::*;
	#[test]
	fn compute_selection_failure_uses_safe_graphics_default() {
		let mut attempts = Vec::new();
		let (flags, result) = select_queue(PyroWaveQueueMode::Compute, |flags| {
			attempts.push(flags);
			if flags == vk::QueueFlags::COMPUTE { -1 } else { SUCCESS }
		});
		assert_eq!(flags, vk::QueueFlags::GRAPHICS);
		assert_eq!(result, -1);
		assert_eq!(attempts, [vk::QueueFlags::COMPUTE, vk::QueueFlags::GRAPHICS]);
		let (flags, _) = select_queue(PyroWaveQueueMode::Compute, |_| -1);
		assert_eq!(flags, vk::QueueFlags::GRAPHICS);
	}
	#[test]
	fn auto_never_requests_compute() {
		let (flags, _) = select_queue(PyroWaveQueueMode::Auto, |flags| {
			assert_eq!(flags, vk::QueueFlags::GRAPHICS);
			SUCCESS
		});
		assert_eq!(flags, vk::QueueFlags::GRAPHICS);
	}
	#[test]
	fn only_a_compute_preference_requests_high_priority() {
		assert_eq!(
			requested_global_priority(PyroWaveQueueMode::Compute),
			vk::QueueGlobalPriorityKHR::HIGH
		);
		// Requesting HIGH would move the device to compute, so Auto keeps
		// graphics at normal priority.
		assert_eq!(
			requested_global_priority(PyroWaveQueueMode::Auto),
			vk::QueueGlobalPriorityKHR::MEDIUM
		);
		assert_eq!(
			requested_global_priority(PyroWaveQueueMode::Graphics),
			vk::QueueGlobalPriorityKHR::MEDIUM
		);
	}

	#[test]
	fn replay_state_preserved_on_early_submit_error_and_cleared_on_buffer_replacement() {
		let original_buffers = MappedBufferIdentity {
			bitstream_ptr: 0x1000,
			bitstream_size: 512 * 1024,
			meta_ptr: 0x2000,
			meta_size: 4096,
		};
		let initial_state = LastMappedState {
			hdr: true,
			narrow_range: false,
			import: Duration::from_micros(50),
			submit: Duration::from_micros(100),
			encode_wait: Duration::from_micros(900),
			buffers: original_buffers,
		};

		// Early failure (e.g. overlay allocation before prepare_encode_buffers):
		// mapped readback buffers keep the exact same identity, so replay survives.
		let mut state = Some(initial_state);
		reconcile_last_mapped_after_submit_error(&mut state, || Some(original_buffers));
		assert!(state.is_some());

		// Budget growth replaced the mapped bitstream buffer with a larger one
		// before a later setup step failed: replay must be invalidated.
		let grown_buffers = MappedBufferIdentity {
			bitstream_size: 768 * 1024,
			..original_buffers
		};
		reconcile_last_mapped_after_submit_error(&mut state, || Some(grown_buffers));
		assert!(state.is_none());

		// Allocation failure left a null mapped buffer handle: probe returns
		// None and replay must be invalidated.
		let mut state = Some(initial_state);
		reconcile_last_mapped_after_submit_error(&mut state, || None);
		assert!(state.is_none());
	}

	#[test]
	fn scan_meta_packets_matches_scalar_across_lengths_and_edges() {
		let patterns: Vec<Vec<RawBitstreamPacket>> = vec![
			vec![],
			vec![RawBitstreamPacket {
				offset_u32: 0,
				num_words: 0,
			}],
			vec![RawBitstreamPacket {
				offset_u32: 10,
				num_words: 1,
			}],
			vec![RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: u32::MAX,
			}],
			(0..19u32)
				.map(|i| RawBitstreamPacket {
					offset_u32: i * 100,
					num_words: if i % 3 == 0 { 0 } else { 2 + (i % 7) },
				})
				.collect(),
			(0..37u32)
				.map(|i| RawBitstreamPacket {
					offset_u32: if i == 17 { u32::MAX - 5 } else { i * 17 },
					num_words: if i == 23 {
						1
					} else if i % 2 == 0 {
						0
					} else {
						8
					},
				})
				.collect(),
		];
		for meta in &patterns {
			assert_eq!(scan_meta_packets(meta), scan_meta_packets_scalar(meta));
		}
		// Ensure zero-length entries with huge offsets never poison max_end_words.
		let zero_with_huge_offset = [
			RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: 0,
			},
			RawBitstreamPacket {
				offset_u32: 4,
				num_words: 6,
			},
			RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: 0,
			},
			RawBitstreamPacket {
				offset_u32: 12,
				num_words: 8,
			},
			RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: 0,
			},
		];
		assert_eq!(scan_meta_packets(&zero_with_huge_offset), (14, 2, 20, false));
	}
}
