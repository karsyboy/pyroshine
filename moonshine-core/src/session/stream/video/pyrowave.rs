//! Safe, deliberately small wrapper around the PyroWave 1.1 C API (upstream
//! 1.0 plus the color-metadata and overlay-layer additions of
//! `vendor/pyrowave-patches/`).
//!
//! The shared library is loaded at runtime. This keeps the conventional Vulkan
//! Video codecs usable on systems where PyroWave is not installed, while the
//! package definition still builds and pins the vendored source.

use std::ffi::{CStr, c_void};
use std::ptr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ash::vk;
use pixelforge::VideoContext;

use super::format::{
	BitDepth, ChromaFormat, ColorPrimaries, ColorRange, MatrixCoefficients, NegotiatedVideoFormat, TransferFunction,
};
use super::pipeline::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace, MAX_OVERLAYS, OverlayContent, OverlayFormat};

mod device;
mod ffi;
mod mapped;
mod timings;

pub use self::device::PyroWaveQueueMode;
use self::device::{Device, DmabufDesc, ImportedImage};
use self::ffi::{
	Api, ColorMetadata, EncoderCreateInfo, EncoderHandle, ImageView, Overlay, OverlayLayer, RateControl, SUCCESS,
	ScaledEncodeInfo, check, check_frame,
};
pub(crate) use self::mapped::{MappedPyroWaveFrame, RawBitstreamPacket};
use self::timings::GpuTimings;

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

/// The bytes each frame of a `bitrate` stream may take, or `None` outside wire v1's 1 KiB to
/// 3 MiB frames.
pub(crate) fn wire_v1_frame_budget(bitrate: usize, fps: u32) -> Option<usize> {
	let divisor = (fps as usize).checked_mul(8)?;
	let bytes = bitrate.checked_div(divisor)? & !3;
	(1024..=PYROWAVE_MAX_FRAME_BYTES - 8).contains(&bytes).then_some(bytes)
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
	/// Per-frame DMA-BUF imports performed in the current diagnostic window.
	imports_this_window: u64,
	/// Imports held only after a `SourceAccess::Unknown` failure (device loss)
	/// so they are not destroyed while GPU work might still reference them.
	retained_on_unknown: Vec<ImportedImage>,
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
			imports_this_window: 0,
			retained_on_unknown: Vec::new(),
			consecutive_near_limit_frames: 0,
			last_limit_warning: None,
			scaling_logged: false,
			transfer_logged: false,
			sdr_content_as_sdr: false,
			last_mapped: None,
		})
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
		let mut imported_images: [Option<ImportedImage>; 1 + MAX_OVERLAYS] = [const { None }; 1 + MAX_OVERLAYS];
		let (source_image, view) = DmabufDesc::from_frame(frame)
			.ok_or_else(|| {
				EncodeFailure::new(
					EncodeStage::Import,
					Recovery::DropFrame,
					SourceAccess::NotSubmitted,
					"compositor exported a DMA-BUF without planes",
				)
			})
			.and_then(|desc| Self::import_image(&self.device, &desc))?;
		imported_images[0] = Some(source_image);
		self.imports_this_window += 1;
		let mut imported_count = 1usize;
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
		// pointer (copied during the call); DMA-BUF layers are imported for this
		// single submission and destroyed once the encode fence signals.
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
					let (overlay_image, overlay_view) = Self::import_image(&self.device, &desc)?;
					imported_images[imported_count] = Some(overlay_image);
					imported_count += 1;
					self.imports_this_window += 1;
					(false, overlay_view, *opaque)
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
			if !err.releases_source() {
				self.retained_on_unknown.extend(imported_images.into_iter().flatten());
			}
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
		let (mapped, buffers) = match Self::read_mapped_raw(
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
		) {
			Ok(ok) => ok,
			Err(err) => {
				if !err.releases_source() {
					self.retained_on_unknown.extend(imported_images.into_iter().flatten());
				}
				return Err(err);
			},
		};
		// The GPU fence has signaled (`read_mapped_raw` succeeded), so release
		// this frame's imported DMA-BUFs immediately instead of keeping them in
		// RADV's device-wide BO list across frames.
		drop(imported_images);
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
		let imports = std::mem::take(&mut self.imports_this_window);
		tracing::info!(
			imports,
			retained_imports = self.retained_on_unknown.len(),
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

	pub(crate) fn import_cache_len(&self) -> usize {
		self.retained_on_unknown.len()
	}

	pub(crate) fn device_name(&self) -> &str {
		&self.device.name
	}
}

impl Drop for PyroWaveEncoder {
	fn drop(&mut self) {
		// Any imports retained after an unknown-completion error must be
		// destroyed before the device; clear them explicitly before destroying
		// the encoder.
		self.retained_on_unknown.clear();
		// SAFETY: this wrapper owns the encoder and packetization waited for the
		// last queued frame before returning it.
		unsafe { (self.device.api.destroy_encoder)(self.handle) };
	}
}

#[cfg(test)]
mod tests {
	use crate::session::stream::video::pyrowave::device::drm_fourcc_to_vk;
	use crate::session::stream::video::pyrowave::ffi::API_VERSION;
	use crate::session::stream::video::pyrowave::ffi::ERROR_GENERIC;
	use crate::session::stream::video::pyrowave::ffi::ERROR_NO_VULKAN;
	use crate::session::stream::video::pyrowave::ffi::ERROR_NOT_IMPLEMENTED;
	use crate::session::stream::video::pyrowave::ffi::LIBRARY_SONAME;
	use crate::session::stream::video::pyrowave::ffi::ResultCode;
	use crate::session::stream::video::pyrowave::ffi::frame_failure;
	use crate::session::stream::video::pyrowave::ffi::library_candidates;
	use std::os::fd::AsRawFd;
	use std::path::PathBuf;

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
		let encoder = PyroWaveEncoder::new(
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
				let result = PyroWaveEncoder::import_image(&encoder.device, &desc).map(|_| ());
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
	use crate::session::stream::video::pyrowave::device::requested_global_priority;
	use crate::session::stream::video::pyrowave::device::select_queue;
	use crate::session::stream::video::pyrowave::mapped::scan_meta_packets;
	use crate::session::stream::video::pyrowave::mapped::scan_meta_packets_scalar;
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
