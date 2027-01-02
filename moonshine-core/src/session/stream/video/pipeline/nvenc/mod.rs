//! NVENC encoding on the capture GPU, zero-copy through CUDA.
//!
//! `libcuda.so.1` and `libnvidia-encode.so.1` (both part of the NVIDIA
//! driver) are loaded at runtime, so hosts without them are unaffected. The
//! CUDA device is the one whose UUID equals the capture Vulkan device's; no
//! other GPU is used.
//!
//! Input buffers are Vulkan buffers exported as opaque file descriptors and
//! imported into CUDA, registered with NVENC as pitched device memory in the
//! converter's own layout: the converter writes each frame into one
//! ([`Target::Buffer`]) and waits for its fence before [`NvencEncoder::encode`]
//! submits it, which orders the write before the encoder's read. A buffer is
//! handed out again only after its frame was read back.
//!
//! Frames: P1 preset with ultra-low-latency tuning, an IDR on start and on
//! request, P frames otherwise, constant bitrate with a one-frame buffer.
//! Lost frames are invalidated in the encoder's reference list (NVENC picks an
//! older reference) when the GPU supports it, else an IDR re-anchors the stream.

mod recovery;
pub(crate) mod sys;

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use ash::vk;
use ash::vk::TaggedStructure;
use pixelforge::{ColorDescription, VideoContext};
use sys::*;

use super::backend::{EncodeError, NativeFormat, PacketFuture};
use super::convert::{ConvertFormat, Layout, Target};
use crate::session::stream::video::{BitDepth, ChromaFormat, NegotiatedVideoFormat, VideoCodec};

#[cfg(test)]
mod failure_tests;
pub(super) mod library;
mod profile;
mod readback;

use self::library::{
	CAPS_PARAM_VER, CONFIG_VER, CREATE_BITSTREAM_BUFFER_VER, CudaContext, INITIALIZE_PARAMS_VER,
	MAP_INPUT_RESOURCE_VER, NVENCAPI_VERSION, OPEN_SESSION_VER, PIC_PARAMS_VER, PRESET_CONFIG_VER, RC_PARAMS_VER,
	RECONFIGURE_PARAMS_VER, REGISTER_RESOURCE_VER, nvenc, status_name,
};
use self::profile::{PRESET_P1, Profile, profile, same_guid};
use self::readback::{Job, Shared, Slot, readback};

/// Row pitch alignment of the input buffers.
const ROW_ALIGNMENT: u32 = 256;
const SLOT_TIMEOUT: Duration = Duration::from_secs(5);
/// Lost frames NVENC is asked to invalidate before an IDR is cheaper.
const MAX_INVALIDATIONS: u64 = 16;
const CUDA_EXTERNAL_MEMORY_DEDICATED: u32 = 1;

/// The color description NVENC encodes with and a requested change it has
/// not accepted yet. NVENC applies a change by reconfiguring before the next
/// frame, which can fail; until it succeeds the change remains pending.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ColorState {
	applied: ColorDescription,
	pending: Option<ColorDescription>,
}

impl ColorState {
	fn new(applied: ColorDescription) -> Self {
		Self { applied, pending: None }
	}

	/// Request `description`; requesting the applied one cancels a pending
	/// change.
	fn request(&mut self, description: ColorDescription) {
		self.pending = (description != self.applied).then_some(description);
	}

	/// NVENC accepted `description`.
	fn accepted(&mut self, description: ColorDescription) {
		self.applied = description;
		if self.pending == Some(description) {
			self.pending = None;
		}
	}
}

/// An NVENC encoder of one stream epoch.
pub(crate) struct NvencEncoder {
	shared: Arc<Shared>,
	vulkan: VideoContext,
	slots: Vec<Slot>,
	layout: Layout,
	extent: (u32, u32),
	buffer_format: NV_ENC_BUFFER_FORMAT,
	config: Box<NV_ENC_CONFIG>,
	init: Box<NV_ENC_INITIALIZE_PARAMS>,
	codec: VideoCodec,
	width: u32,
	height: u32,
	reference_invalidation: bool,
	recovery: recovery::Recovery,
	bitrate_ceiling: u32,
	pending_bitrate: u32,
	/// Input buffers: see `conventional_input_slots`.
	input_slots: usize,
	current: usize,
	submitted: u64,
	idr_pending: bool,
	color: ColorState,
	jobs: Option<std::sync::mpsc::Sender<Job>>,
	readback: Option<std::thread::JoinHandle<()>>,
}

// SAFETY: owned NVENC/CUDA handles and Vulkan handles of the capture device,
// used from the encoding thread; see `Shared` for the readback thread.
unsafe impl Send for NvencEncoder {}

impl NvencEncoder {
	pub(crate) fn new(vulkan: &VideoContext, format: NativeFormat) -> Result<Self, String> {
		let profile = profile(format.codec, format.chroma, format.bit_depth)?;
		let api = nvenc()?;
		let cuda = CudaContext::for_vulkan(vulkan)?;
		let session = {
			let _current = cuda.push().map_err(|e| e.to_string())?;
			let mut params = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
				version: OPEN_SESSION_VER,
				deviceType: NV_ENC_DEVICE_TYPE_CUDA,
				device: cuda.context.cast(),
				apiVersion: NVENCAPI_VERSION,
				// SAFETY: plain-data structure; zero is valid for the rest.
				..unsafe { std::mem::zeroed() }
			};
			let mut session = std::ptr::null_mut();
			let open = api.nvEncOpenEncodeSessionEx.ok_or("NVENC has no session entry point")?;
			// SAFETY: valid parameters and output pointer.
			let status = unsafe { open(&mut params, &mut session) };
			if status != NV_ENC_SUCCESS {
				return Err(format!("NVENC session: {}", status_name(status)));
			}
			session
		};
		let input_slots = super::credits::conventional_input_slots();
		let shared = Arc::new(Shared {
			api,
			session,
			cuda,
			lock: Mutex::new(()),
			busy: Mutex::new(vec![false; input_slots]),
			freed: Condvar::new(),
			lost: OnceLock::new(),
		});

		let extent = if format.chroma == ChromaFormat::Yuv420 {
			(format.width.next_multiple_of(2), format.height.next_multiple_of(2))
		} else {
			(format.width, format.height)
		};
		let layout = Layout::aligned(profile.convert, extent, ROW_ALIGNMENT)?;
		// SAFETY: plain-data structures; zero is valid until filled below.
		let config: Box<NV_ENC_CONFIG> = Box::new(unsafe { std::mem::zeroed() });
		let init: Box<NV_ENC_INITIALIZE_PARAMS> = Box::new(unsafe { std::mem::zeroed() });
		let mut encoder = Self {
			shared,
			vulkan: vulkan.clone(),
			slots: Vec::new(),
			layout,
			extent,
			buffer_format: profile.buffer_format,
			config,
			init,
			codec: format.codec,
			width: format.width,
			height: format.height,
			reference_invalidation: false,
			recovery: recovery::Recovery::default(),
			bitrate_ceiling: format.bitrate,
			pending_bitrate: format.bitrate,
			input_slots,
			current: 0,
			submitted: 0,
			idr_pending: true,
			color: ColorState::new(format.color),
			jobs: None,
			readback: None,
		};
		// Drop releases everything created so far if a step fails.
		encoder.initialize(&profile, &format).map_err(|e| e.to_string())?;
		encoder.create_buffers().map_err(|e| e.to_string())?;
		let (jobs, receiver) = std::sync::mpsc::channel();
		let shared = encoder.shared.clone();
		encoder.readback = Some(
			std::thread::Builder::new()
				.name("nvenc-readback".into())
				.spawn(move || {
					crate::session::scheduling::wake_early();
					readback(shared, receiver)
				})
				.map_err(|e| format!("cannot start the NVENC readback thread: {e}"))?,
		);
		encoder.jobs = Some(jobs);
		tracing::info!(
			profile = profile.label,
			width = format.width,
			height = format.height,
			reference_invalidation = encoder.reference_invalidation,
			"Created NVENC encoder"
		);
		Ok(encoder)
	}

	fn caps(&self, codec: GUID, capability: NV_ENC_CAPS) -> i32 {
		let mut param = NV_ENC_CAPS_PARAM {
			version: CAPS_PARAM_VER,
			capsToQuery: capability,
			..Default::default()
		};
		let mut value = 0;
		let Some(get) = self.shared.api.nvEncGetEncodeCaps else {
			return 0;
		};
		// SAFETY: valid session and outputs.
		let status = unsafe { get(self.shared.session, codec, &mut param, &mut value) };
		if status == NV_ENC_SUCCESS { value } else { 0 }
	}

	fn initialize(&mut self, profile: &Profile, format: &NativeFormat) -> Result<(), EncodeError> {
		let shared = self.shared.clone();
		let api = shared.api;
		let _current = shared.cuda.push()?;

		let mut count = 0u32;
		let mut codecs = [GUID::default(); 16];
		// SAFETY: valid session; the array holds 16 entries.
		unsafe {
			shared.check(
				api.nvEncGetEncodeGUIDs.ok_or(EncodeError::native("NVENC table"))?(
					shared.session,
					codecs.as_mut_ptr(),
					codecs.len() as u32,
					&mut count,
				),
				"encode GUIDs",
			)?;
		}
		if !codecs[..count as usize]
			.iter()
			.any(|codec| same_guid(codec, &profile.codec))
		{
			return Err(EncodeError::native(format!(
				"this GPU's NVENC has no {} encoder",
				profile.label
			)));
		}
		if format.chroma == ChromaFormat::Yuv444 && self.caps(profile.codec, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE) == 0 {
			return Err(EncodeError::native(format!(
				"this GPU's NVENC has no {} encoder",
				profile.label
			)));
		}
		if format.bit_depth == BitDepth::Ten && self.caps(profile.codec, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE) == 0 {
			return Err(EncodeError::native(format!(
				"this GPU's NVENC has no {} encoder",
				profile.label
			)));
		}
		let (max_width, max_height) = (
			self.caps(profile.codec, NV_ENC_CAPS_WIDTH_MAX),
			self.caps(profile.codec, NV_ENC_CAPS_HEIGHT_MAX),
		);
		if format.width as i32 > max_width || format.height as i32 > max_height {
			return Err(EncodeError::native(format!(
				"NVENC {} encodes at most {max_width}x{max_height}",
				profile.label
			)));
		}
		self.reference_invalidation = self.caps(profile.codec, NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION) != 0;

		// SAFETY: plain-data structure; the preset query fills it.
		let mut preset: NV_ENC_PRESET_CONFIG = unsafe { std::mem::zeroed() };
		preset.version = PRESET_CONFIG_VER;
		preset.presetCfg.version = CONFIG_VER;
		// SAFETY: valid session, GUIDs and output.
		unsafe {
			shared.check(
				api.nvEncGetEncodePresetConfigEx
					.ok_or(EncodeError::native("NVENC table"))?(
					shared.session,
					profile.codec,
					PRESET_P1,
					NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
					&mut preset,
				),
				"preset configuration",
			)?;
		}
		*self.config = preset.presetCfg;
		let config = &mut *self.config;
		config.version = CONFIG_VER;
		config.profileGUID = profile.profile;
		config.gopLength = NVENC_INFINITE_GOPLENGTH;
		config.frameIntervalP = 1;
		let rc = &mut config.rcParams;
		rc.version = RC_PARAMS_VER;
		rc.rateControlMode = NV_ENC_PARAMS_RC_CBR;
		rc.averageBitRate = format.bitrate;
		rc.maxBitRate = format.bitrate;
		// One frame of buffer, starting full, as on the other backends.
		rc.vbvBufferSize = (u64::from(format.bitrate) / u64::from(format.fps.max(1))) as u32;
		rc.vbvInitialDelay = rc.vbvBufferSize;
		rc.set_zeroReorderDelay(1);
		rc.set_enableLookahead(0);
		self.apply_codec_config(format.chroma, format.bit_depth, format.color);

		// SAFETY: apply_codec_config initialized the union member for this codec.
		let (retained, searched) = unsafe {
			let codec = &self.config.encodeCodecConfig;
			match self.codec {
				VideoCodec::H264 => (codec.h264Config.maxNumRefFrames, codec.h264Config.numRefL0),
				VideoCodec::Hevc => (codec.hevcConfig.maxNumRefFramesInDPB, codec.hevcConfig.numRefL0),
				VideoCodec::Av1 => (codec.av1Config.maxNumRefFramesInDPB, codec.av1Config.numFwdRefs),
				VideoCodec::PyroWave => (0, 0),
			}
		};
		// What the driver's preset left on costs encode time: 0 is off or the
		// driver's own choice.
		let rc = &self.config.rcParams;
		tracing::debug!(
			multi_pass = rc.multiPass,
			spatial_aq = rc.enableAQ(),
			temporal_aq = rc.enableTemporalAQ(),
			key_frame_scale = rc.lowDelayKeyFrameScale,
			retained_references = retained,
			searched_references = searched,
			"NVENC preset"
		);
		self.recovery = recovery::Recovery::new(retained);
		let init = &mut *self.init;
		init.version = INITIALIZE_PARAMS_VER;
		init.encodeGUID = profile.codec;
		init.presetGUID = PRESET_P1;
		init.encodeWidth = format.width;
		init.encodeHeight = format.height;
		init.darWidth = format.width;
		init.darHeight = format.height;
		init.frameRateNum = format.fps;
		init.frameRateDen = 1;
		init.enableEncodeAsync = 0;
		init.enablePTD = 1;
		init.encodeConfig = &mut *self.config;
		init.maxEncodeWidth = format.width;
		init.maxEncodeHeight = format.height;
		init.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
		init.bufferFormat = profile.buffer_format;
		// SAFETY: valid session and parameters (the config lives in `self`).
		unsafe {
			shared.check(
				api.nvEncInitializeEncoder.ok_or(EncodeError::native("NVENC table"))?(shared.session, &mut *self.init),
				"initialize encoder",
			)
		}
	}

	/// Codec-specific fields: chroma, bit depth, color description, headers
	/// on every IDR, no periodic IDR.
	fn apply_codec_config(&mut self, chroma: ChromaFormat, depth: BitDepth, color: ColorDescription) {
		let chroma_idc = if chroma == ChromaFormat::Yuv444 { 3 } else { 1 };
		let depth_minus8 = u32::from(depth.bits()) - 8;
		// Chroma position is defined for 4:2:0 only.
		let chroma_location = if chroma == ChromaFormat::Yuv420 {
			color.chroma_location
		} else {
			pixelforge::ChromaLocation::Unspecified
		};
		let loc_type = chroma_location.h26x_loc_type();
		let vui = NV_ENC_CONFIG_H264_VUI_PARAMETERS {
			videoSignalTypePresentFlag: 1,
			videoFormat: NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED,
			videoFullRangeFlag: u32::from(color.full_range),
			colourDescriptionPresentFlag: 1,
			// NVENC's VUI enumerations are the ITU-T H.273 code points.
			colourPrimaries: u32::from(color.color_primaries) as _,
			transferCharacteristics: u32::from(color.transfer_characteristics) as _,
			colourMatrix: u32::from(color.matrix_coefficients) as _,
			chromaSampleLocationFlag: u32::from(loc_type.is_some()),
			chromaSampleLocationTop: u32::from(loc_type.unwrap_or(0)),
			chromaSampleLocationBot: u32::from(loc_type.unwrap_or(0)),
			bitstreamRestrictionFlag: 1,
			..Default::default()
		};
		let codec = &mut self.config.encodeCodecConfig;
		// SAFETY: writing the union member of the session's codec.
		unsafe {
			match self.codec {
				VideoCodec::H264 => {
					let h264 = &mut codec.h264Config;
					h264.set_repeatSPSPPS(1);
					h264.idrPeriod = NVENC_INFINITE_GOPLENGTH;
					h264.chromaFormatIDC = chroma_idc;
					h264.level = NV_ENC_LEVEL_AUTOSELECT;
					h264.h264VUIParameters = vui;
				},
				VideoCodec::Hevc => {
					let hevc = &mut codec.hevcConfig;
					hevc.set_repeatSPSPPS(1);
					hevc.idrPeriod = NVENC_INFINITE_GOPLENGTH;
					hevc.set_chromaFormatIDC(chroma_idc);
					hevc.set_pixelBitDepthMinus8(depth_minus8);
					hevc.level = NV_ENC_LEVEL_AUTOSELECT;
					hevc.hevcVUIParameters = vui;
				},
				VideoCodec::Av1 => {
					let av1 = &mut codec.av1Config;
					av1.set_repeatSeqHdr(1);
					av1.set_outputAnnexBFormat(0);
					av1.idrPeriod = NVENC_INFINITE_GOPLENGTH;
					av1.set_chromaFormatIDC(chroma_idc);
					av1.set_inputPixelBitDepthMinus8(depth_minus8);
					av1.set_pixelBitDepthMinus8(depth_minus8);
					av1.colorPrimaries = vui.colourPrimaries;
					av1.transferCharacteristics = vui.transferCharacteristics;
					av1.matrixCoefficients = vui.colourMatrix;
					av1.colorRange = u32::from(color.full_range);
					av1.chromaSamplePosition = u32::from(chroma_location.av1_sample_position());
				},
				VideoCodec::PyroWave => {},
			}
		}
	}

	fn create_buffers(&mut self) -> Result<(), EncodeError> {
		let shared = self.shared.clone();
		let api = shared.api;
		let cuda = shared.cuda.cuda;
		let _current = shared.cuda.push()?;
		let device = self.vulkan.device();
		let external_memory_fd = ash::khr::external_memory_fd::Device::load(self.vulkan.instance(), device);
		for _ in 0..self.input_slots {
			let mut slot = Slot {
				buffer: vk::Buffer::null(),
				memory: vk::DeviceMemory::null(),
				external: std::ptr::null_mut(),
				pointer: 0,
				registered: std::ptr::null_mut(),
				bitstream: std::ptr::null_mut(),
			};
			let result = (|| -> Result<(), EncodeError> {
				let vk_error = |what: &str| {
					let what = what.to_string();
					move |e: vk::Result| EncodeError::native(format!("NVENC input buffer {what}: {e}"))
				};
				let mut external_info = vk::ExternalMemoryBufferCreateInfo::default()
					.handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
				let info = vk::BufferCreateInfo::default()
					.size(self.layout.size)
					.usage(
						// Written by the converter's shader; the others replay a still picture.
						vk::BufferUsageFlags::STORAGE_BUFFER
							| vk::BufferUsageFlags::TRANSFER_SRC
							| vk::BufferUsageFlags::TRANSFER_DST,
					)
					.sharing_mode(vk::SharingMode::EXCLUSIVE)
					.push(&mut external_info);
				// SAFETY: valid create info on the capture device.
				slot.buffer = unsafe { device.create_buffer(&info, None) }.map_err(vk_error("creation"))?;
				// SAFETY: plain query on a valid buffer.
				let requirements = unsafe { device.get_buffer_memory_requirements(slot.buffer) };
				let memory_type = self
					.vulkan
					.find_memory_type(requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
					.ok_or_else(|| EncodeError::native("no device-local memory for the NVENC input buffer"))?;
				let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(slot.buffer);
				let mut export =
					vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
				let allocate = vk::MemoryAllocateInfo::default()
					.allocation_size(requirements.size)
					.memory_type_index(memory_type)
					.push(&mut export)
					.push(&mut dedicated);
				// SAFETY: valid allocation chain.
				slot.memory = unsafe { device.allocate_memory(&allocate, None) }.map_err(vk_error("memory"))?;
				// SAFETY: fresh buffer and memory on the same device.
				unsafe { device.bind_buffer_memory(slot.buffer, slot.memory, 0) }.map_err(vk_error("bind"))?;
				let fd_info = vk::MemoryGetFdInfoKHR::default()
					.memory(slot.memory)
					.handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
				// SAFETY: exportable memory; the descriptor is handed to CUDA.
				let fd = unsafe { external_memory_fd.get_memory_fd(&fd_info) }.map_err(vk_error("export"))?;
				let mut handle = CUDA_EXTERNAL_MEMORY_HANDLE_DESC {
					type_: CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
					size: requirements.size,
					flags: CUDA_EXTERNAL_MEMORY_DEDICATED,
					..Default::default()
				};
				handle.handle.fd = fd;
				// SAFETY: valid descriptor; CUDA owns `fd` on success.
				let status = unsafe { (cuda.import_external_memory)(&mut slot.external, &handle) };
				if status != CUDA_SUCCESS {
					// SAFETY: CUDA did not take the descriptor.
					unsafe { libc::close(fd) };
					return Err(EncodeError::native(format!(
						"NVENC input buffer CUDA import: {}",
						cuda.error(status)
					)));
				}
				let mapping = CUDA_EXTERNAL_MEMORY_BUFFER_DESC {
					offset: 0,
					size: self.layout.size,
					..Default::default()
				};
				// SAFETY: valid external memory covering the mapping.
				let status =
					unsafe { (cuda.external_memory_get_mapped_buffer)(&mut slot.pointer, slot.external, &mapping) };
				cuda.check(status, "NVENC input buffer CUDA mapping")
					.map_err(EncodeError::native)?;
				let mut register = NV_ENC_REGISTER_RESOURCE {
					version: REGISTER_RESOURCE_VER,
					resourceType: NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
					width: self.extent.0,
					height: self.layout.luma_rows(),
					pitch: self.layout.row_pitch_bytes(),
					resourceToRegister: slot.pointer as *mut c_void,
					bufferFormat: self.buffer_format,
					bufferUsage: NV_ENC_INPUT_IMAGE,
					// SAFETY: plain-data structure; zero is valid for the rest.
					..unsafe { std::mem::zeroed() }
				};
				if self.layout.plane_count() > 1 {
					register.chromaOffset[0] = self.layout.chroma_offset * 4;
				}
				if let Some(cr) = self.layout.cr_offset() {
					register.chromaOffset[1] = cr * 4;
				}
				// SAFETY: valid session and CUDA allocation.
				unsafe {
					shared.check(
						api.nvEncRegisterResource.ok_or(EncodeError::native("NVENC table"))?(
							shared.session,
							&mut register,
						),
						"register input buffer",
					)?;
				}
				slot.registered = register.registeredResource;
				let mut bitstream = NV_ENC_CREATE_BITSTREAM_BUFFER {
					version: CREATE_BITSTREAM_BUFFER_VER,
					..Default::default()
				};
				// SAFETY: valid session.
				unsafe {
					shared.check(
						api.nvEncCreateBitstreamBuffer
							.ok_or(EncodeError::native("NVENC table"))?(
							shared.session, &mut bitstream
						),
						"create bitstream buffer",
					)?;
				}
				slot.bitstream = bitstream.bitstreamBuffer;
				Ok(())
			})();
			// Pushed even on failure so Drop releases the partial slot.
			self.slots.push(slot);
			result?;
		}
		Ok(())
	}

	/// The converter output this encoder reads, the extent to convert and the
	/// row alignment of its input buffers.
	pub(crate) fn conversion(&self) -> (ConvertFormat, (u32, u32), u32) {
		(self.layout.format, self.extent, ROW_ALIGNMENT)
	}

	pub(crate) fn set_bitrate(&mut self, requested: u32) -> Result<u32, EncodeError> {
		let accepted = super::backend::bounded_bitrate(requested, self.bitrate_ceiling)?;
		let previous = self.pending_bitrate;
		self.pending_bitrate = accepted;
		if let Err(error) = self.apply_bitrate() {
			self.pending_bitrate = previous;
			return Err(error);
		}
		Ok(accepted)
	}

	/// Reconfigure a copy, committing parameters only after SDK acceptance.
	/// A bitrate-only change leaves resetEncoder/forceIDR clear.
	fn apply_bitrate(&mut self) -> Result<(), EncodeError> {
		if self.config.rcParams.averageBitRate == self.pending_bitrate {
			return Ok(());
		}
		let mut config = *self.config;
		config.rcParams.averageBitRate = self.pending_bitrate;
		config.rcParams.maxBitRate = self.pending_bitrate;
		config.rcParams.vbvBufferSize =
			self.pending_bitrate / self.init.frameRateNum.max(1) * self.init.frameRateDen.max(1);
		config.rcParams.vbvInitialDelay = config.rcParams.vbvBufferSize;
		let mut init = *self.init;
		init.encodeConfig = &mut config;
		let mut params = NV_ENC_RECONFIGURE_PARAMS {
			version: RECONFIGURE_PARAMS_VER,
			reInitEncodeParams: init,
			// SAFETY: zeroed reserved fields and no reset/IDR request.
			..unsafe { std::mem::zeroed() }
		};
		let shared = &self.shared;
		let _current = shared.cuda.push()?;
		let _session = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
		// SAFETY: config and init copies remain live throughout the call.
		unsafe {
			shared.check(
				shared
					.api
					.nvEncReconfigureEncoder
					.ok_or(EncodeError::native("NVENC reconfigure unavailable"))?(
					shared.session, &mut params
				),
				"live bitrate reconfigure",
			)?;
		}
		*self.config = config;
		Ok(())
	}

	pub(crate) fn next_display_order(&self) -> u64 {
		self.submitted
	}

	pub(crate) fn request_idr(&mut self) {
		self.idr_pending = true;
		self.recovery.reset(self.submitted);
	}

	/// Whether the next frame recovers from the loss by predicting from a
	/// surviving reference; `false` when an IDR follows instead.
	pub(crate) fn invalidate_reference_frames(&mut self, display_order: u64) -> bool {
		if self.idr_pending || !self.reference_invalidation {
			self.request_idr();
			return false;
		}
		let (first, end) = match self.recovery.plan(display_order, self.submitted) {
			recovery::Plan::Idr => {
				self.request_idr();
				return false;
			},
			// Already invalidated: the next frame still recovers.
			recovery::Plan::Covered => return true,
			recovery::Plan::Invalidate { first, end } => (first, end),
		};
		let shared = &self.shared;
		let Some(invalidate) = shared.api.nvEncInvalidateRefFrames else {
			self.idr_pending = true;
			return false;
		};
		let Ok(_current) = shared.cuda.push() else {
			self.idr_pending = true;
			return false;
		};
		let _session = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
		for timestamp in first..end {
			// SAFETY: valid session; timestamps are the frames' inputTimeStamp.
			if unsafe { invalidate(shared.session, timestamp) } != NV_ENC_SUCCESS {
				self.idr_pending = true;
				return false;
			}
		}
		self.recovery.accepted(first, end);
		true
	}

	pub(crate) fn set_color_description(&mut self, description: ColorDescription) -> Result<(), EncodeError> {
		self.color.request(description);
		Ok(())
	}

	fn wait_free(&self, wanted: impl Fn(&[bool]) -> bool) -> Result<(), EncodeError> {
		let busy = self.shared.busy.lock().unwrap_or_else(|e| e.into_inner());
		let (_busy, timeout) = self
			.shared
			.freed
			.wait_timeout_while(busy, SLOT_TIMEOUT, |busy| {
				self.shared.lost.get().is_none() && !wanted(busy)
			})
			.unwrap_or_else(|e| e.into_inner());
		if let Some(message) = self.shared.lost.get() {
			return Err(EncodeError::Native {
				message: message.clone(),
				device_lost: true,
			});
		}
		if timeout.timed_out() {
			return Err(EncodeError::native("NVENC did not finish a frame within 5 s"));
		}
		Ok(())
	}

	pub(crate) fn input_target(&mut self) -> Result<Target, EncodeError> {
		let current = self.current;
		self.wait_free(|busy| !busy[current])?;
		Ok(Target::Buffer {
			buffer: self.slots[current].buffer,
		})
	}

	pub(crate) fn flush(&mut self) -> Result<(), EncodeError> {
		self.wait_free(|busy| busy.iter().all(|b| !b))
	}

	/// Apply a changed color description: reinitialize with the new VUI and
	/// start over with an IDR.
	fn reconfigure(&mut self, description: ColorDescription) -> Result<(), EncodeError> {
		let chroma = if self.layout.format.subsampled() {
			ChromaFormat::Yuv420
		} else {
			ChromaFormat::Yuv444
		};
		let depth = if self.layout.format.bit_depth() == 10 {
			BitDepth::Ten
		} else {
			BitDepth::Eight
		};
		self.apply_codec_config(chroma, depth, description);
		let shared = self.shared.clone();
		let _current = shared.cuda.push()?;
		let _session = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
		self.init.encodeConfig = &mut *self.config;
		let mut params = NV_ENC_RECONFIGURE_PARAMS {
			version: RECONFIGURE_PARAMS_VER,
			reInitEncodeParams: *self.init,
			// SAFETY: plain-data structure.
			..unsafe { std::mem::zeroed() }
		};
		params.set_resetEncoder(1);
		params.set_forceIDR(1);
		// SAFETY: valid session and parameters.
		unsafe {
			shared.check(
				shared
					.api
					.nvEncReconfigureEncoder
					.ok_or(EncodeError::native("NVENC table"))?(shared.session, &mut params),
				"reconfigure",
			)
		}
	}

	pub(crate) fn encode(&mut self, target: Target) -> Result<PacketFuture, EncodeError> {
		let index = self.current;
		if !matches!(target, Target::Buffer { buffer } if buffer == self.slots[index].buffer) {
			return Err(EncodeError::native(
				"encode target is not the current NVENC input buffer",
			));
		}
		if let Some(description) = self.color.pending {
			// The change stays pending until NVENC accepts it: a failed
			// reconfiguration fails this frame (converted for the new
			// description) and is retried with the next one, so no frame is
			// encoded under the previous VUI.
			self.reconfigure(description)?;
			self.color.accepted(description);
			self.idr_pending = true;
		}
		let shared = self.shared.clone();
		let api = shared.api;
		let slot = &self.slots[index];
		let _current = shared.cuda.push()?;
		shared.busy.lock().unwrap_or_else(|e| e.into_inner())[index] = true;
		let submitted = (|| -> Result<NV_ENC_INPUT_PTR, EncodeError> {
			let _session = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
			let mut map = NV_ENC_MAP_INPUT_RESOURCE {
				version: MAP_INPUT_RESOURCE_VER,
				registeredResource: slot.registered,
				// SAFETY: plain-data structure.
				..unsafe { std::mem::zeroed() }
			};
			// SAFETY: valid session and registered resource.
			unsafe {
				shared.check(
					api.nvEncMapInputResource.ok_or(EncodeError::native("NVENC table"))?(shared.session, &mut map),
					"map input",
				)?;
			}
			let mut picture = NV_ENC_PIC_PARAMS {
				version: PIC_PARAMS_VER,
				inputWidth: self.width,
				inputHeight: self.height,
				inputPitch: self.layout.row_pitch_bytes(),
				encodePicFlags: if self.idr_pending {
					NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
				} else {
					0
				},
				inputTimeStamp: self.submitted,
				inputBuffer: map.mappedResource,
				outputBitstream: slot.bitstream,
				bufferFmt: map.mappedBufferFmt,
				pictureStruct: NV_ENC_PIC_STRUCT_FRAME,
				// SAFETY: plain-data structure.
				..unsafe { std::mem::zeroed() }
			};
			// SAFETY: valid session, mapped input and bitstream buffer.
			let status = unsafe {
				api.nvEncEncodePicture.ok_or(EncodeError::native("NVENC table"))?(shared.session, &mut picture)
			};
			if let Err(error) = shared.check(status, "encode") {
				// SAFETY: mapped above, and NVENC rejected the frame.
				return Err(match unsafe { shared.unmap_input(map.mappedResource) } {
					Ok(()) => error,
					Err(unmap) => shared.lose(&EncodeError::native(format!("{error}; {unmap}"))),
				});
			}
			Ok(map.mappedResource)
		})();
		let mapped = match submitted {
			Ok(mapped) => mapped,
			Err(error) => {
				if shared.lost.get().is_none() {
					shared.busy.lock().unwrap_or_else(|e| e.into_inner())[index] = false;
				}
				self.idr_pending = true;
				return Err(error);
			},
		};
		let (reply, receiver) = tokio::sync::oneshot::channel();
		if self.jobs.as_ref().is_none_or(|jobs| {
			jobs.send(Job {
				slot: index,
				mapped,
				bitstream: slot.bitstream,
				reply,
			})
			.is_err()
		}) {
			return Err(shared.lose(&EncodeError::native("the readback thread stopped")));
		}
		if self.idr_pending {
			self.recovery.reset(self.submitted);
		}
		self.idr_pending = false;
		self.submitted += 1;
		self.current = (self.current + 1) % self.slots.len();
		Ok(PacketFuture::Native(receiver))
	}
}

impl Drop for NvencEncoder {
	fn drop(&mut self) {
		self.jobs = None;
		if let Some(thread) = self.readback.take() {
			let _ = thread.join();
		}
		if self.shared.lost.get().is_some() {
			// Fail closed, as the VA-API encoder does: NVENC may still use a
			// frame's buffers, so keep the session, CUDA's imports, the Vulkan
			// buffers behind them and their device until the process ends.
			tracing::error!("Keeping NVENC encoder objects: a submitted frame's buffers were not given back");
			crate::kept::keep((self.shared.clone(), self.vulkan.clone()));
			return;
		}
		let shared = &self.shared;
		let api = shared.api;
		let cuda = shared.cuda.cuda;
		let device = self.vulkan.device();
		{
			let current = shared.cuda.push();
			// SAFETY: every frame was read back; objects are released in
			// reverse order of creation, each only if it was created.
			unsafe {
				for slot in &self.slots {
					if !slot.registered.is_null()
						&& let Some(unregister) = api.nvEncUnregisterResource
					{
						unregister(shared.session, slot.registered);
					}
					if !slot.bitstream.is_null()
						&& let Some(destroy) = api.nvEncDestroyBitstreamBuffer
					{
						destroy(shared.session, slot.bitstream);
					}
				}
				if let Some(destroy) = api.nvEncDestroyEncoder {
					destroy(shared.session);
				}
				for slot in &self.slots {
					if slot.pointer != 0 {
						(cuda.mem_free)(slot.pointer);
					}
					if !slot.external.is_null() {
						(cuda.destroy_external_memory)(slot.external);
					}
				}
			}
			drop(current);
		}
		for slot in &self.slots {
			// SAFETY: conversions into the buffers completed (each was fenced)
			// and CUDA released its imports above.
			unsafe {
				if slot.buffer != vk::Buffer::null() {
					device.destroy_buffer(slot.buffer, None);
				}
				if slot.memory != vk::DeviceMemory::null() {
					device.free_memory(slot.memory, None);
				}
			}
		}
	}
}

/// Create an encoder for this stream format on the capture GPU and encode
/// one frame: the startup probe of an NVENC profile.
pub(crate) fn probe(context: &VideoContext, format: NegotiatedVideoFormat) -> Result<(), String> {
	let mut encoder = NvencEncoder::new(context, NativeFormat::for_probe(format)?)?;
	probe_key_frame(&mut encoder)
}

pub(crate) fn probe_packed(
	context: &VideoContext,
	format: NegotiatedVideoFormat,
) -> Result<crate::session::stream::video::packed_chroma::CodedLimits, String> {
	use crate::session::stream::video::packed_chroma::{CodedLimits, coded_extent};

	let mut native = NativeFormat::for_probe(format)?;
	(native.width, native.height) = coded_extent(1920, 1080).unwrap();
	let mut encoder = NvencEncoder::new(context, native)?;
	probe_key_frame(&mut encoder)?;
	let profile = profile(native.codec, native.chroma, native.bit_depth)?;
	let _current = encoder.shared.cuda.push().map_err(|error| error.to_string())?;
	let cap = |key| encoder.caps(profile.codec, key).max(0) as u32;
	Ok(CodedLimits {
		min: (cap(NV_ENC_CAPS_WIDTH_MIN), cap(NV_ENC_CAPS_HEIGHT_MIN)),
		max: (cap(NV_ENC_CAPS_WIDTH_MAX), cap(NV_ENC_CAPS_HEIGHT_MAX)),
	})
}

fn probe_key_frame(encoder: &mut NvencEncoder) -> Result<(), String> {
	let target = encoder.input_target().map_err(|e| e.to_string())?;
	let PacketFuture::Native(receiver) = encoder.encode(target).map_err(|e| e.to_string())? else {
		unreachable!("NVENC frames resolve through the readback thread")
	};
	let packet = receiver
		.blocking_recv()
		.map_err(|_| "NVENC readback stopped".to_string())?
		.map_err(|e| e.to_string())?;
	if !packet.is_key_frame || packet.data.len() < 8 {
		return Err("NVENC encoded no key frame".into());
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn color_changes_stay_pending_until_accepted() {
		let sdr = ColorDescription::bt709();
		let hdr = ColorDescription::bt2020_pq();
		let mut color = ColorState::new(sdr);
		color.request(sdr);
		assert_eq!(color.pending, None, "the applied description needs no change");
		color.request(hdr);
		assert_eq!(color.pending, Some(hdr));
		// A failed reconfiguration does not call `accepted`: the next frame
		// retries the same change.
		assert_eq!(color.pending, Some(hdr));
		color.accepted(hdr);
		assert_eq!(
			color,
			ColorState {
				applied: hdr,
				pending: None
			}
		);
		// Back to SDR, then to the applied HDR before NVENC accepted SDR.
		color.request(sdr);
		assert_eq!(color.pending, Some(sdr));
		color.request(hdr);
		assert_eq!(color.pending, None);
	}
}
