//! VA-API H.264, HEVC and AV1 encoding on the capture GPU. Raw frames stay
//! on the GPU: the converter's output is copied into the encoder's surfaces.
//!
//! libva is loaded at runtime (`libva.so.2`, `libva-drm.so.2`), so hosts
//! without it are unaffected. The display is opened on the capture GPU's own
//! render node (from its Vulkan DRM identity), never on another GPU.
//!
//! Input surfaces are allocated by the driver in the layout its encoder reads
//! (tiled, possibly a packed 4:4:4 format), exported as DMA-BUF and imported
//! into the capture Vulkan device, one single-plane image per layer: the color
//! converter copies each frame into them ([`Target::ExternalPlanes`]), handing
//! them over through `VK_QUEUE_FAMILY_FOREIGN_EXT` because the VA driver is not
//! the Vulkan driver. The converter waits for its fence before
//! [`VaapiEncoder::encode`] submits the surface, which orders the write before
//! the encoder's read; a surface is handed out again only after its encode was
//! read back, or, when a submission failed after the driver may have accepted
//! it, after the surface was synced. When completion cannot be established
//! the encoder fails closed: the stream ends and the VA objects are never
//! destroyed under the driver.
//!
//! Frames: an IDR (AV1 key frame) on start and on request, otherwise P
//! frames (low-delay B frames where the driver needs them; AV1 inter frames)
//! predicting from the previous frame, constant bitrate with a one-frame
//! buffer, no frame skipping, no filler. Reference invalidation re-anchors
//! with an IDR.

mod av1;
mod bits;
mod h264;
mod hevc;
mod recovery;
pub(crate) mod sys;

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use ash::vk;
use pixelforge::{ColorDescription, VideoContext};
use sys::*;

use super::backend::{EncodeError, NativeFormat, PROBE_EXTENT, PacketFuture};
use super::convert::{ConvertFormat, Target};
use crate::session::stream::video::{BitDepth, ChromaFormat, VideoCodec};

mod buffers;
mod library;
mod profile;
mod readback;
mod surface;

use self::buffers::Buffers;
use self::library::Display;
use self::profile::{
	Kind, Profile, entrypoint_label, entrypoint_order, listed_entrypoints, profile, remember_verified,
	verified_entrypoint,
};
use self::readback::{Job, Shared, Slot, readback};
use self::surface::{format_label, import_layers};

/// How long `input_target`/`flush` wait for the readback thread before the
/// encoder is declared hung.
const SLOT_TIMEOUT: Duration = Duration::from_secs(5);

unsafe extern "C" fn log_error(_: *mut c_void, message: *const c_char) {
	// SAFETY: libva passes a NUL-terminated message.
	let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
	tracing::warn!(message = message.trim_end(), "libva");
}

unsafe extern "C" fn log_info(_: *mut c_void, message: *const c_char) {
	// SAFETY: as above.
	let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
	tracing::debug!(message = message.trim_end(), "libva");
}

/// Frame geometry and rate control shared by the codec writers.
pub(super) struct Setup {
	pub width: u32,
	pub height: u32,
	/// Surface extent: the frame rounded up to 16 luma samples.
	pub coded_width: u32,
	pub coded_height: u32,
	pub fps: u32,
	pub bitrate: u32,
	pub max_references: usize,
	pub chroma_444: bool,
	pub bit_depth: u32,
	pub color: ColorDescription,
}

impl Setup {
	/// Luma samples cropped on the right and at the bottom.
	pub(super) fn crop(&self) -> (u32, u32) {
		(self.coded_width - self.width, self.coded_height - self.height)
	}
}

/// One frame's position in the reference structure.
pub(super) struct Frame {
	pub idr: bool,
	pub retained: [Option<(VASurfaceID, u64)>; recovery::MAX_REFS],
	/// Frames since the last IDR (0 for the IDR itself).
	pub index_since_idr: u64,
	/// IDRs before this one (`idr_pic_id`).
	pub idr_count: u64,
	/// Reconstructed-picture surface.
	pub recon: VASurfaceID,
	/// The reference picture and its `index_since_idr`.
	pub reference: Option<(VASurfaceID, u64)>,
}

enum Codec {
	H264(h264::H264),
	Hevc(hevc::Hevc),
	Av1(av1::Av1),
}

/// A failed submission. `accepted`: `vaBeginPicture` succeeded, so the driver
/// may have taken work that still reads the input surface and writes its
/// coded buffer; the slot is freed only once that work is known to be done.
struct SubmitError {
	error: EncodeError,
	accepted: bool,
}

impl From<EncodeError> for SubmitError {
	fn from(error: EncodeError) -> Self {
		Self { error, accepted: false }
	}
}

/// A VA-API encoder of one stream epoch.
pub(crate) struct VaapiEncoder {
	shared: Arc<Shared>,
	vulkan: VideoContext,
	node: PathBuf,
	profile: VAProfile,
	entrypoint: VAEntrypoint,
	config: VAConfigID,
	context: VAContextID,
	slots: Vec<Slot>,
	recon: Vec<VASurfaceID>,
	dpb: recovery::Dpb,
	codec: Codec,
	setup: Setup,
	bitrate_ceiling: u32,
	installed_bitrate: u32,
	packed_headers: u32,
	convert: ConvertFormat,
	/// Input surfaces with their coded buffers: see `conventional_input_slots`.
	input_slots: usize,
	current: usize,
	submitted: u64,
	index_since_idr: u64,
	idr_count: u64,
	idr_pending: bool,
	jobs: Option<std::sync::mpsc::Sender<Job>>,
	readback: Option<std::thread::JoinHandle<()>>,
}

// SAFETY: VA handles are plain IDs owned by this encoder; Vulkan handles
// belong to the capture device, which is used from the encoding thread only.
unsafe impl Send for VaapiEncoder {}

impl VaapiEncoder {
	/// Create the encoder on `vulkan`'s GPU for `format`, with the first
	/// entry point that initializes (see [`entrypoint_order`]).
	pub(crate) fn new(vulkan: &VideoContext, format: NativeFormat) -> Result<Self, String> {
		Self::create(vulkan, format, |_| Ok(()))
	}

	/// Create the encoder with each usable entry point in order until one
	/// initializes and passes `verify`.
	fn create(
		vulkan: &VideoContext,
		format: NativeFormat,
		verify: impl Fn(&mut Self) -> Result<(), String>,
	) -> Result<Self, String> {
		let profile = profile(format.codec, format.chroma, format.bit_depth)?;
		if !vulkan.has_queue_family_foreign() {
			return Err("the capture GPU's Vulkan driver lacks VK_EXT_queue_family_foreign, \
			            which hands VA-API surfaces between the two drivers"
				.into());
		}
		let node = crate::gpu::render_node(vulkan)
			.ok_or("the capture GPU's Vulkan driver reports no DRM render node for VA-API")?;
		let display = Arc::new(Display::open(&node)?);
		let order = entrypoint_order(
			&listed_entrypoints(&display, profile.profile),
			verified_entrypoint(&node, profile.profile),
		);
		if order.is_empty() {
			return Err(format!("{} has no VA-API {} encoder", display.vendor, profile.label));
		}
		let mut reasons = Vec::new();
		for entrypoint in order {
			let attempt = Self::with_entrypoint(vulkan, format, &profile, display.clone(), &node, entrypoint)
				.and_then(|mut encoder| verify(&mut encoder).map(|()| encoder));
			match attempt {
				Ok(encoder) => return Ok(encoder),
				Err(reason) => {
					tracing::debug!(
						profile = profile.label,
						entrypoint = entrypoint_label(entrypoint),
						reason,
						"VA-API entry point unusable"
					);
					reasons.push(format!("{} entry point: {reason}", entrypoint_label(entrypoint)));
				},
			}
		}
		Err(reasons.join("; "))
	}

	fn with_entrypoint(
		vulkan: &VideoContext,
		format: NativeFormat,
		profile: &Profile,
		display: Arc<Display>,
		node: &Path,
		entrypoint: VAEntrypoint,
	) -> Result<Self, String> {
		let va = display.va;
		let raw = display.raw;

		let mut attributes = [
			VAConfigAttrib {
				type_: VAConfigAttribRTFormat,
				value: 0,
			},
			VAConfigAttrib {
				type_: VAConfigAttribRateControl,
				value: 0,
			},
			VAConfigAttrib {
				type_: VAConfigAttribEncPackedHeaders,
				value: 0,
			},
		];
		// SAFETY: valid display and attribute array.
		let status = unsafe {
			(va.get_config_attributes)(
				raw,
				profile.profile,
				entrypoint,
				attributes.as_mut_ptr(),
				attributes.len() as c_int,
			)
		};
		display.check(status, "config attributes").map_err(|e| e.to_string())?;
		let [rt, rc, packed] = attributes.map(|a| a.value);
		let mut references = VAConfigAttrib {
			type_: VAConfigAttribEncMaxRefFrames,
			value: 0,
		};
		// SAFETY: a single valid attribute and the already selected profile.
		let refs_status = unsafe { (va.get_config_attributes)(raw, profile.profile, entrypoint, &mut references, 1) };
		// EncMaxRefFrames bounds the *active list*, which stays at one.
		// We allocate the retained reconstructions ourselves. Four short-term
		// entries fit H.264/HEVC's DPB at every selected level, and both VA
		// picture parameter arrays; no additional prediction references or
		// reorder delay are enabled. Unknown capability keeps one entry.
		let max_references = if refs_status == VA_STATUS_SUCCESS as i32
			&& references.value != VA_ATTRIB_NOT_SUPPORTED
			&& references.value & 0xffff >= 1
			&& profile.kind != Kind::Av1
		{
			recovery::MAX_REFS
		} else {
			1
		};
		// Codec tools: HEVC features, block sizes and prediction directions;
		// AV1 features and their two extensions.
		let mut codec_attributes = match profile.kind {
			Kind::H264 => Vec::new(),
			Kind::Hevc => vec![
				VAConfigAttribEncHEVCFeatures,
				VAConfigAttribEncHEVCBlockSizes,
				VAConfigAttribPredictionDirection,
			],
			Kind::Av1 => vec![VAConfigAttribEncAV1, VAConfigAttribEncAV1Ext1, VAConfigAttribEncAV1Ext2],
		}
		.into_iter()
		.map(|type_| VAConfigAttrib { type_, value: 0 })
		.collect::<Vec<_>>();
		if !codec_attributes.is_empty() {
			// SAFETY: valid display and attribute array.
			let status = unsafe {
				(va.get_config_attributes)(
					raw,
					profile.profile,
					entrypoint,
					codec_attributes.as_mut_ptr(),
					codec_attributes.len() as c_int,
				)
			};
			display.check(status, "codec attributes").map_err(|e| e.to_string())?;
		}
		let tool = |index: usize| codec_attributes.get(index).map_or(VA_ATTRIB_NOT_SUPPORTED, |a| a.value);
		if rt == VA_ATTRIB_NOT_SUPPORTED || rt & profile.rt_format == 0 {
			return Err(format!(
				"{} cannot encode {} surfaces",
				profile.label,
				format_label(profile.convert)
			));
		}
		if rc == VA_ATTRIB_NOT_SUPPORTED || rc & VA_RC_CBR == 0 {
			return Err(format!("{} has no constant-bitrate rate control", profile.label));
		}
		let required = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE;
		if packed == VA_ATTRIB_NOT_SUPPORTED || packed & required != required {
			return Err(format!(
				"{} does not take packed sequence and picture headers",
				profile.label
			));
		}
		let wanted = if profile.kind == Kind::Av1 {
			required
		} else {
			// Packed slice headers where the driver takes them, as FFmpeg and
			// GStreamer send them: Mesa codes slices only from packed headers.
			required | (packed & VA_ENC_PACKED_HEADER_SLICE)
		};

		let coded_width = format.width.next_multiple_of(16);
		let coded_height = format.height.next_multiple_of(16);
		tracing::debug!(
			reported_refs = references.value,
			retained_refs = max_references,
			"VA-API reference retention"
		);
		let setup = Setup {
			width: format.width,
			height: format.height,
			coded_width,
			coded_height,
			fps: format.fps,
			bitrate: format.bitrate,
			max_references,
			chroma_444: format.chroma == ChromaFormat::Yuv444,
			bit_depth: u32::from(format.bit_depth.bits()),
			color: format.color,
		};
		let codec = match profile.kind {
			Kind::H264 => Codec::H264(h264::H264::new(&setup)),
			Kind::Hevc => Codec::Hevc(hevc::Hevc::new(
				&setup,
				hevc::Tools::from_attributes(tool(0), tool(1), tool(2)),
			)),
			Kind::Av1 => {
				// Mesa codes the frame size rounded up to 8 samples and no
				// render size, so the client would decode a larger picture
				// than negotiated (RX 9070 XT, Mesa 26.2).
				if display.vendor.starts_with("Mesa")
					&& !(format.width.is_multiple_of(8) && format.height.is_multiple_of(8))
				{
					return Err(format!(
						"{} codes AV1 frames in multiples of 8 samples, not {}x{}",
						display.vendor, format.width, format.height
					));
				}
				let tools = av1::Tools::from_attributes(tool(0), tool(1), tool(2))
					.ok_or_else(|| format!("{} offers no usable transform mode", profile.label))?;
				Codec::Av1(av1::Av1::new(&setup, tools)?)
			},
		};

		let mut config_attributes = [
			VAConfigAttrib {
				type_: VAConfigAttribRTFormat,
				value: profile.rt_format,
			},
			VAConfigAttrib {
				type_: VAConfigAttribRateControl,
				value: VA_RC_CBR,
			},
			VAConfigAttrib {
				type_: VAConfigAttribEncPackedHeaders,
				value: wanted,
			},
		];
		let mut config = VA_INVALID_ID;
		// SAFETY: valid display, attributes and output.
		let status = unsafe {
			(va.create_config)(
				raw,
				profile.profile,
				entrypoint,
				config_attributes.as_mut_ptr(),
				config_attributes.len() as c_int,
				&mut config,
			)
		};
		display.check(status, "create config").map_err(|e| e.to_string())?;

		let input_slots = super::credits::conventional_input_slots();
		let shared = Arc::new(Shared {
			display,
			lock: Mutex::new(()),
			busy: Mutex::new(vec![false; input_slots]),
			freed: Condvar::new(),
			lost: AtomicBool::new(false),
		});
		let mut encoder = Self {
			shared,
			vulkan: vulkan.clone(),
			node: node.to_path_buf(),
			profile: profile.profile,
			entrypoint,
			config,
			context: VA_INVALID_ID,
			slots: Vec::new(),
			recon: Vec::new(),
			dpb: recovery::Dpb::new(max_references),
			codec,
			setup,
			packed_headers: wanted,
			convert: profile.convert,
			input_slots,
			current: 0,
			submitted: 0,
			index_since_idr: 0,
			idr_count: 0,
			bitrate_ceiling: format.bitrate,
			installed_bitrate: format.bitrate,
			idr_pending: true,
			jobs: None,
			readback: None,
		};
		// Drop releases whatever was created if a later step fails.
		encoder.create_resources(profile)?;
		let (jobs, receiver) = std::sync::mpsc::channel();
		let shared = encoder.shared.clone();
		encoder.readback = Some(
			std::thread::Builder::new()
				.name("vaapi-readback".into())
				.spawn(move || readback(shared, receiver))
				.map_err(|e| format!("cannot start the VA-API readback thread: {e}"))?,
		);
		encoder.jobs = Some(jobs);
		tracing::info!(
			driver = %encoder.shared.display.vendor,
			profile = profile.label,
			entrypoint = entrypoint_label(entrypoint),
			coded_width,
			coded_height,
			"Created VA-API encoder"
		);
		Ok(encoder)
	}

	fn create_resources(&mut self, profile: &Profile) -> Result<(), String> {
		let va = self.shared.display.va;
		let raw = self.shared.display.raw;
		let (width, height) = (self.setup.coded_width, self.setup.coded_height);
		let mut attributes = [
			VASurfaceAttrib {
				type_: VASurfaceAttribPixelFormat,
				flags: VA_SURFACE_ATTRIB_SETTABLE,
				value: VAGenericValue {
					type_: VAGenericValueTypeInteger,
					value: _VAGenericValue__bindgen_ty_1 {
						i: profile.fourcc as i32,
					},
				},
			},
			VASurfaceAttrib {
				type_: VASurfaceAttribUsageHint,
				flags: VA_SURFACE_ATTRIB_SETTABLE,
				value: VAGenericValue {
					type_: VAGenericValueTypeInteger,
					value: _VAGenericValue__bindgen_ty_1 {
						i: (VA_SURFACE_ATTRIB_USAGE_HINT_ENCODER | VA_SURFACE_ATTRIB_USAGE_HINT_EXPORT) as i32,
					},
				},
			},
		];
		let mut surfaces = vec![VA_INVALID_SURFACE; self.input_slots + self.setup.max_references + 1];
		// SAFETY: valid display, output array and attributes.
		let status = unsafe {
			(va.create_surfaces)(
				raw,
				profile.rt_format,
				width,
				height,
				surfaces.as_mut_ptr(),
				surfaces.len() as c_uint,
				attributes.as_mut_ptr(),
				attributes.len() as c_uint,
			)
		};
		self.shared
			.display
			.check(status, "create surfaces")
			.map_err(|e| e.to_string())?;
		self.recon = surfaces[self.input_slots..].to_vec();
		for &surface in &surfaces[..self.input_slots] {
			self.slots.push(Slot {
				surface,
				coded: VA_INVALID_ID,
				images: [vk::Image::null(); 2],
				memories: Vec::new(),
				planes: 0,
			});
		}

		// SAFETY: valid display, config and render-target array.
		let status = unsafe {
			(va.create_context)(
				raw,
				self.config,
				width as c_int,
				height as c_int,
				VA_PROGRESSIVE as c_int,
				surfaces.as_mut_ptr(),
				surfaces.len() as c_int,
				&mut self.context,
			)
		};
		self.shared
			.display
			.check(status, "create context")
			.map_err(|e| e.to_string())?;

		// A raw frame bounds any coded frame of these settings.
		let samples = u64::from(width) * u64::from(height);
		let bytes_per_sample = if self.setup.chroma_444 { 3 } else { 2 } * if self.setup.bit_depth > 8 { 2 } else { 1 };
		let coded_size = (samples * bytes_per_sample).clamp(1 << 20, 256 << 20) as c_uint;
		for index in 0..self.input_slots {
			let mut coded = VA_INVALID_ID;
			// SAFETY: valid display and context; no initial data.
			let status = unsafe {
				(va.create_buffer)(
					raw,
					self.context,
					VAEncCodedBufferType,
					coded_size,
					1,
					std::ptr::null_mut(),
					&mut coded,
				)
			};
			self.shared
				.display
				.check(status, "create coded buffer")
				.map_err(|e| e.to_string())?;
			self.slots[index].coded = coded;
			let (images, memories, planes) = self.import_surface(self.slots[index].surface)?;
			let slot = &mut self.slots[index];
			slot.images = images;
			slot.memories = memories;
			slot.planes = planes;
		}
		Ok(())
	}

	/// Export `surface` and import its layers into the capture Vulkan device.
	fn import_surface(&self, surface: VASurfaceID) -> Result<([vk::Image; 2], Vec<vk::DeviceMemory>, usize), String> {
		let display = &self.shared.display;
		let mut descriptor = VADRMPRIMESurfaceDescriptor::default();
		// SAFETY: valid display and surface; the descriptor receives the fds.
		let status = unsafe {
			(display.va.export_surface_handle)(
				display.raw,
				surface,
				VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
				VA_EXPORT_SURFACE_WRITE_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
				(&mut descriptor as *mut VADRMPRIMESurfaceDescriptor).cast(),
			)
		};
		display.check(status, "export surface").map_err(|e| e.to_string())?;
		let result = import_layers(
			&self.vulkan,
			&descriptor,
			self.convert,
			(self.setup.coded_width, self.setup.coded_height),
		);
		for object in &descriptor.objects[..descriptor.num_objects as usize] {
			// SAFETY: the export transferred these descriptors to us; Vulkan
			// imported duplicates.
			unsafe { libc::close(object.fd) };
		}
		result
	}

	/// The converter output this encoder reads, and the extent to convert.
	pub(crate) fn conversion(&self) -> (ConvertFormat, (u32, u32)) {
		(self.convert, (self.setup.coded_width, self.setup.coded_height))
	}

	pub(crate) fn set_bitrate(&mut self, requested: u32) -> Result<u32, EncodeError> {
		let accepted = super::backend::bounded_bitrate(requested, self.bitrate_ceiling)?;
		self.setup.bitrate = accepted;
		Ok(accepted)
	}

	#[cfg(test)]
	pub(crate) fn reference_capacity(&self) -> usize {
		self.setup.max_references
	}

	pub(crate) fn next_display_order(&self) -> u64 {
		self.submitted
	}

	pub(crate) fn request_idr(&mut self) {
		self.idr_pending = true;
		self.dpb.clear();
	}

	/// Whether the next frame recovers from the loss by predicting from a
	/// surviving reference; `false` when an IDR follows instead.
	pub(crate) fn invalidate_reference_frames(&mut self, display_order: u64) -> bool {
		if matches!(self.codec, Codec::Av1(_)) || display_order >= self.submitted {
			self.request_idr();
			return false;
		}
		self.dpb.invalidate(display_order);
		if self.dpb.anchor().is_none() {
			self.request_idr();
			return false;
		}
		true
	}

	pub(crate) fn set_color_description(&mut self, description: ColorDescription) -> Result<(), EncodeError> {
		if self.setup.color != description {
			self.setup.color = description;
			// The new VUI goes out with the next IDR's sequence header.
			self.idr_pending = true;
		}
		Ok(())
	}

	/// Wait until slot `index` was read back.
	fn wait_free(&self, wanted: impl Fn(&[bool]) -> bool) -> Result<(), EncodeError> {
		let busy = self.shared.busy.lock().unwrap_or_else(|e| e.into_inner());
		let lost = || self.shared.lost.load(Ordering::Acquire);
		let (_busy, timeout) = self
			.shared
			.freed
			.wait_timeout_while(busy, SLOT_TIMEOUT, |busy| !lost() && !wanted(busy))
			.unwrap_or_else(|e| e.into_inner());
		if lost() {
			// Terminal: an input surface may still be in use by the driver.
			return Err(EncodeError::Native {
				message: "VA-API could not establish that a submitted frame completed".into(),
				device_lost: true,
			});
		}
		if timeout.timed_out() {
			return Err(EncodeError::native("VA-API encoder did not finish a frame within 5 s"));
		}
		Ok(())
	}

	pub(crate) fn input_target(&mut self) -> Result<Target, EncodeError> {
		let current = self.current;
		self.wait_free(|busy| !busy[current])?;
		let slot = &self.slots[current];
		Ok(Target::ExternalPlanes {
			images: slot.images,
			count: slot.planes,
		})
	}

	pub(crate) fn flush(&mut self) -> Result<(), EncodeError> {
		self.wait_free(|busy| busy.iter().all(|b| !b))
	}

	pub(crate) fn encode(&mut self, target: Target) -> Result<PacketFuture, EncodeError> {
		let index = self.current;
		let slot = &self.slots[index];
		if !matches!(target, Target::ExternalPlanes { images, .. } if images == slot.images) {
			return Err(EncodeError::native(
				"encode target is not the current VA-API input surface",
			));
		}
		let idr = self.idr_pending || self.dpb.anchor().is_none();
		if idr {
			self.index_since_idr = 0;
			self.dpb.clear();
		}
		// Current output never aliases any decoder-retained reconstruction.
		let recon = *self
			.recon
			.iter()
			.find(|&&surface| !self.dpb.contains(surface))
			.ok_or_else(|| EncodeError::native("no free reconstructed surface"))?;
		let frame = Frame {
			retained: self.dpb.references(),
			idr,
			index_since_idr: self.index_since_idr,
			idr_count: self.idr_count,
			recon,
			reference: if idr {
				None
			} else {
				self.dpb.anchor().map(|r| (r.surface, r.codec_order))
			},
		};
		let (surface, coded) = (slot.surface, slot.coded);
		self.shared.busy.lock().unwrap_or_else(|e| e.into_inner())[index] = true;
		if let Err(SubmitError { error, accepted }) = self.submit(&frame, surface, coded) {
			// The reference chain is unknown after a failed submission.
			self.idr_pending = true;
			self.dpb.clear();
			if !accepted {
				self.shared.busy.lock().unwrap_or_else(|e| e.into_inner())[index] = false;
				return Err(error);
			}
			// The slot stays busy until the readback thread, after every
			// earlier frame, has synced the surface. It stays current, so the
			// next frame waits for that.
			let drain = Job {
				slot: index,
				surface,
				coded,
				key_frame: false,
				prefix: &[],
				reply: None,
			};
			if self.jobs.as_ref().is_none_or(|jobs| jobs.send(drain).is_err()) {
				self.shared.mark_lost();
				return Err(EncodeError::Native {
					message: format!("{error}; VA-API readback thread stopped before the frame was synced"),
					device_lost: true,
				});
			}
			return Err(error);
		}
		let (reply, receiver) = tokio::sync::oneshot::channel();
		let job = Job {
			slot: index,
			surface,
			coded,
			key_frame: idr,
			prefix: if matches!(self.codec, Codec::Av1(_)) {
				&av1::TEMPORAL_DELIMITER
			} else {
				&[]
			},
			reply: Some(reply),
		};
		if self.jobs.as_ref().is_none_or(|jobs| jobs.send(job).is_err()) {
			return Err(EncodeError::native("VA-API readback thread stopped"));
		}
		if idr {
			self.idr_pending = false;
			self.idr_count += 1;
		}
		self.installed_bitrate = self.setup.bitrate;
		self.dpb.push(frame.recon, self.submitted, frame.index_since_idr);
		self.index_since_idr += 1;
		self.submitted += 1;
		self.current = (self.current + 1) % self.slots.len();
		Ok(PacketFuture::Native(receiver))
	}

	fn submit(&self, frame: &Frame, surface: VASurfaceID, coded: VABufferID) -> Result<(), SubmitError> {
		let display = &self.shared.display;
		let mut buffers = Buffers {
			display,
			context: self.context,
			ids: Vec::with_capacity(12),
		};
		if let Codec::Av1(codec) = &self.codec {
			self.av1_buffers(codec, &mut buffers, frame, coded)?;
		} else {
			self.annex_b_buffers(&mut buffers, frame, coded)?;
		}
		if !frame.idr && self.setup.bitrate != self.installed_bitrate {
			// RC/HRD change at the next picture; reset=0 preserves prediction.
			buffers.rate_control(&self.setup)?;
		}
		let _submitting = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
		let va = display.va;
		// SAFETY: valid display, context, surface and parameter buffers, which
		// stay alive until after vaEndPicture (`buffers` drops last).
		unsafe {
			display.check((va.begin_picture)(display.raw, self.context, surface), "begin picture")?;
			let rendered = (va.render_picture)(
				display.raw,
				self.context,
				buffers.ids.as_mut_ptr(),
				buffers.ids.len() as c_int,
			);
			let ended = (va.end_picture)(display.raw, self.context);
			display
				.check(rendered, "render picture")
				.and_then(|()| display.check(ended, "end picture"))
				.map_err(|error| SubmitError { error, accepted: true })
		}
	}

	/// Parameter buffers and packed headers of an H.264/HEVC frame.
	fn annex_b_buffers(&self, buffers: &mut Buffers<'_>, frame: &Frame, coded: VABufferID) -> Result<(), EncodeError> {
		if frame.idr {
			let (sequence_header, picture_header) = match &self.codec {
				Codec::H264(codec) => codec.headers(&self.setup),
				Codec::Hevc(codec) => codec.headers(&self.setup),
				Codec::Av1(_) => unreachable!("AV1 has its own buffers"),
			};
			match &self.codec {
				Codec::H264(codec) => buffers.value(VAEncSequenceParameterBufferType, &codec.sequence(&self.setup))?,
				Codec::Hevc(codec) => buffers.value(VAEncSequenceParameterBufferType, &codec.sequence(&self.setup))?,
				Codec::Av1(_) => unreachable!("AV1 has its own buffers"),
			}
			buffers.rate_control(&self.setup)?;
			if self.packed_headers & VA_ENC_PACKED_HEADER_SEQUENCE != 0 {
				buffers.packed_header(VAEncPackedHeaderSequence, &sequence_header)?;
			}
			if self.packed_headers & VA_ENC_PACKED_HEADER_PICTURE != 0 {
				buffers.packed_header(VAEncPackedHeaderPicture, &picture_header)?;
			}
		}
		let slice_header = (self.packed_headers & VA_ENC_PACKED_HEADER_SLICE != 0).then(|| match &self.codec {
			Codec::H264(codec) => codec.slice_header(frame),
			Codec::Hevc(codec) => codec.slice_header(frame),
			Codec::Av1(_) => unreachable!("AV1 has its own buffers"),
		});
		match &self.codec {
			Codec::H264(codec) => {
				let (picture, slice) = codec.frame(frame, coded);
				buffers.value(VAEncPictureParameterBufferType, &picture)?;
				if let Some((header, bits)) = &slice_header {
					buffers.packed_header_bits(VAEncPackedHeaderSlice, header, *bits)?;
				}
				buffers.value(VAEncSliceParameterBufferType, &slice)?;
			},
			Codec::Hevc(codec) => {
				let (picture, slice) = codec.frame(frame, coded);
				buffers.value(VAEncPictureParameterBufferType, &picture)?;
				if let Some((header, bits)) = &slice_header {
					buffers.packed_header_bits(VAEncPackedHeaderSlice, header, *bits)?;
				}
				buffers.value(VAEncSliceParameterBufferType, &slice)?;
			},
			Codec::Av1(_) => unreachable!("AV1 has its own buffers"),
		}
		Ok(())
	}

	/// Parameter buffers and packed OBUs of an AV1 frame: the sequence header
	/// (key frames) and the frame header, each its own packed unit, then the
	/// single tile group. The temporal delimiter is prepended on readback.
	fn av1_buffers(
		&self,
		codec: &av1::Av1,
		buffers: &mut Buffers<'_>,
		frame: &Frame,
		coded: VABufferID,
	) -> Result<(), EncodeError> {
		let sequence_header = frame.idr.then(|| codec.sequence_header(&self.setup));
		let header = codec.frame_header(frame);
		// The driver locates obu_size from the start of all packed units.
		let header_offset = sequence_header.as_ref().map_or(0, Vec::len) as u32;
		if frame.idr {
			buffers.value(VAEncSequenceParameterBufferType, &codec.sequence(&self.setup))?;
			buffers.rate_control(&self.setup)?;
		}
		let picture = codec.picture(&self.setup, frame, coded, &header, header_offset);
		buffers.value(VAEncPictureParameterBufferType, &picture)?;
		if let Some(sequence_header) = &sequence_header {
			buffers.packed_header(VAEncPackedHeaderSequence, sequence_header)?;
		}
		buffers.packed_header(VAEncPackedHeaderPicture, &header.obu)?;
		buffers.value(VAEncSliceParameterBufferType, &av1::Av1::tile_group())
	}
}

impl Drop for VaapiEncoder {
	fn drop(&mut self) {
		// The readback thread finishes every submitted frame, then exits.
		self.jobs = None;
		if let Some(thread) = self.readback.take() {
			let _ = thread.join();
		}
		let device = self.vulkan.device();
		for slot in &self.slots {
			// SAFETY: conversions into these images completed (each was
			// fenced). The imports only reference the surfaces' DMA-BUFs, so
			// they are released even if the VA driver may still use them.
			unsafe {
				for &image in &slot.images[..slot.planes] {
					device.destroy_image(image, None);
				}
				for &memory in &slot.memories {
					device.free_memory(memory, None);
				}
			}
		}
		if self.shared.lost.load(Ordering::Acquire) {
			// Fail closed: never destroy surfaces, buffers or the context the
			// driver may still use, nor terminate their display.
			tracing::error!("Keeping VA-API encoder objects: a submitted frame's completion is unknown");
			std::mem::forget(self.shared.clone());
			return;
		}
		let display = &self.shared.display;
		let va = display.va;
		// SAFETY: every frame was read back or synced; IDs are destroyed
		// child-first.
		unsafe {
			for slot in &self.slots {
				if slot.coded != VA_INVALID_ID {
					(va.destroy_buffer)(display.raw, slot.coded);
				}
			}
			if self.context != VA_INVALID_ID {
				(va.destroy_context)(display.raw, self.context);
			}
			let mut surfaces: Vec<VASurfaceID> = self
				.slots
				.iter()
				.map(|slot| slot.surface)
				.chain(self.recon.iter().copied())
				.filter(|&surface| surface != VA_INVALID_SURFACE)
				.collect();
			if !surfaces.is_empty() {
				(va.destroy_surfaces)(display.raw, surfaces.as_mut_ptr(), surfaces.len() as c_int);
			}
			if self.config != VA_INVALID_ID {
				(va.destroy_config)(display.raw, self.config);
			}
		}
	}
}

/// Create an encoder for `codec`/`chroma`/`depth` on the capture GPU and
/// encode one frame: the startup probe of a VA-API profile.
pub(crate) fn probe(
	context: &VideoContext,
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
) -> Result<(), String> {
	profile(codec, chroma, depth)?;
	let format = NativeFormat {
		codec,
		chroma,
		bit_depth: depth,
		width: PROBE_EXTENT.0,
		height: PROBE_EXTENT.1,
		fps: 60,
		bitrate: 10_000_000,
		color: ColorDescription::srgb(),
	};
	// Each entry point must encode a frame; streams then use the one that did.
	let encoder = VaapiEncoder::create(context, format, encode_key_frame)?;
	remember_verified(&encoder.node, encoder.profile, encoder.entrypoint);
	Ok(())
}

/// Encode one frame and check that it is a key frame.
fn encode_key_frame(encoder: &mut VaapiEncoder) -> Result<(), String> {
	let target = encoder.input_target().map_err(|e| e.to_string())?;
	let PacketFuture::Native(receiver) = encoder.encode(target).map_err(|e| e.to_string())? else {
		unreachable!("VA-API frames resolve through the readback thread")
	};
	let packet = receiver
		.blocking_recv()
		.map_err(|_| "VA-API readback stopped".to_string())?
		.map_err(|e| e.to_string())?;
	if !packet.is_key_frame || packet.data.len() < 8 {
		return Err("VA-API encoded no key frame".into());
	}
	Ok(())
}

#[cfg(test)]
mod tests;
