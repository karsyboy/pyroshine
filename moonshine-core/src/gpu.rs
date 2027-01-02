//! Capture/encode identity contract. Select and independently verify the capture GPU;
//! never infer identity from enumeration order, vendor IDs, or device names.
use ash::vk;
use ash::vk::TaggedStructure;
use pixelforge::{DeviceSelector, VideoContext, VideoContextBuilder, VideoInstance};
use std::ffi::{CStr, OsStr, OsString};
use std::fs::File;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::sync::{Mutex, OnceLock, PoisonError};

/// NVIDIA's PCI vendor ID.
pub(crate) const NVIDIA: u32 = 0x10de;

/// The PCI vendor of the GPU with this render node, or with a link to it.
pub(crate) fn vendor_of(render_node: &std::path::Path) -> Option<u32> {
	let node = std::fs::canonicalize(render_node).ok()?;
	let path = std::path::Path::new("/sys/class/drm")
		.join(node.file_name()?)
		.join("device/vendor");
	let vendor = std::fs::read_to_string(path).ok()?;
	u32::from_str_radix(vendor.trim().strip_prefix("0x")?, 16).ok()
}

/// Stable identity of the verified Vulkan device, independent of render-node numbering.
pub(crate) fn device_uuid(context: &VideoContext) -> [u8; 16] {
	let mut ids = vk::PhysicalDeviceIDProperties::default();
	let mut props = vk::PhysicalDeviceProperties2::default().push(&mut ids);
	// SAFETY: core Vulkan 1.1 query on the live physical device.
	unsafe {
		context
			.instance()
			.get_physical_device_properties2(context.physical_device(), &mut props);
	}
	ids.device_uuid
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptureIdentity {
	render: (i64, i64),
	pci: Option<(u32, u32, u32, u32)>,
}

impl CaptureIdentity {
	fn from_file(file: &File) -> Result<Self, String> {
		let metadata = file
			.metadata()
			.map_err(|e| format!("Cannot stat capture DRM device: {e}"))?;
		if !metadata.file_type().is_char_device() {
			return Err("Capture render node must be a DRM character device".into());
		}
		let render = (libc::major(metadata.rdev()) as i64, libc::minor(metadata.rdev()) as i64);
		// Resolve by device number, so /dev/dri/by-path and custom symlinks work.
		let pci = std::fs::canonicalize(format!("/sys/dev/char/{}:{}/device", render.0, render.1))
			.ok()
			.and_then(|p| p.file_name()?.to_str().and_then(parse_pci));
		Ok(Self { render, pci })
	}

	fn matches(&self, drm: Option<(i64, i64)>, pci: Option<(u32, u32, u32, u32)>) -> bool {
		// DRM is authoritative if advertised. PCI is a fallback for drivers
		// lacking VK_EXT_physical_device_drm, never a vendor/device-ID guess.
		match drm {
			Some(render) => self.render == render,
			None => self.pci.is_some() && self.pci == pci,
		}
	}
}

fn parse_pci(address: &str) -> Option<(u32, u32, u32, u32)> {
	let fields: Vec<_> = address.split([':', '.']).collect();
	if fields.len() != 4 {
		return None;
	}
	Some((
		u32::from_str_radix(fields[0], 16).ok()?,
		u32::from_str_radix(fields[1], 16).ok()?,
		u32::from_str_radix(fields[2], 16).ok()?,
		u32::from_str_radix(fields[3], 16).ok()?,
	))
}

/// Build and verify against the *opened* DRM node used for GBM/EGL. All
/// encoder/import contexts in a session clone this verified context.
///
/// The context does not require Vulkan Video encode: a capture GPU without it
/// (Intel Xe2 and newer, where ANV exposes no encode, or any driver without
/// the extensions) still captures, converts and runs PyroWave, which encodes
/// with compute. Conventional profiles are then absent from the probe, so
/// they are never advertised; [`encode_status`] says why.
/// The settings every capture context, and the instance they share, use.
fn video_builder() -> VideoContextBuilder {
	VideoContextBuilder::new().app_name("Pyroshine")
}

/// The Vulkan instance every capture context is made on, for the whole process.
///
/// A context per stream with an instance of its own makes the Vulkan loader
/// unload the driver after each stream and load it again for the next. Each
/// reload costs a driver initialization, and NVIDIA's driver does not survive
/// many: `libnvidia-tls.so` uses static TLS, which glibc does not give back,
/// so after about 26 reloads `vkCreateInstance` fails with
/// `VK_ERROR_INCOMPATIBLE_DRIVER` (upstream Moonshine #265). Each context still
/// gets a device of its own, which dropping it destroys. A failed creation is
/// not kept, so the next stream tries again.
fn shared_video_instance() -> Result<VideoInstance, String> {
	static INSTANCE: Mutex<Option<VideoInstance>> = Mutex::new(None);
	let mut instance = INSTANCE.lock().unwrap_or_else(PoisonError::into_inner);
	if let Some(instance) = instance.as_ref() {
		return Ok(instance.clone());
	}
	let created = video_builder()
		.build_instance()
		.map_err(|e| format!("Failed to create the encoder's Vulkan instance: {e}"))?;
	tracing::debug!("Created the encoder's Vulkan instance; streams share it.");
	Ok(instance.insert(created).clone())
}

pub(crate) fn capture_context(file: &File) -> Result<VideoContext, String> {
	let capture = CaptureIdentity::from_file(file)?;
	let instance = shared_video_instance()?;
	let context = video_builder()
		.device_selector(DeviceSelector {
			drm_render_node: capture.render,
			pci_bus: capture.pci,
		})
		.allow_without_encode(true)
		.build_on(&instance)
		.map_err(|e| {
			format!(
				"Failed to initialize Vulkan on capture DRM {:?} (PCI {:?}): {e}",
				capture.render, capture.pci
			)
		})?;
	let extensions = unsafe {
		context
			.instance()
			.enumerate_device_extension_properties(context.physical_device())
	}
	.map_err(|e| format!("Cannot query Vulkan device identity extensions: {e}"))?;
	let has = |name: &CStr| {
		extensions
			.iter()
			.any(|ext| unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) } == name)
	};
	let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
	let mut pci = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
	let mut ids = vk::PhysicalDeviceIDProperties::default();
	let mut props = vk::PhysicalDeviceProperties2::default().push(&mut ids);
	if has(ash::ext::physical_device_drm::NAME) {
		props = props.push(&mut drm);
	}
	if has(ash::ext::pci_bus_info::NAME) {
		props = props.push(&mut pci);
	}
	// SAFETY: supported property structures and the live context remain valid.
	unsafe {
		context
			.instance()
			.get_physical_device_properties2(context.physical_device(), &mut props);
	}
	let name = unsafe { CStr::from_ptr(props.properties.device_name.as_ptr()) }.to_string_lossy();
	let drm_id = (drm.has_render != 0).then_some((drm.render_major, drm.render_minor));
	let pci_id =
		has(ash::ext::pci_bus_info::NAME).then_some((pci.pci_domain, pci.pci_bus, pci.pci_device, pci.pci_function));
	if !capture.matches(drm_id, pci_id) {
		return Err(format!(
			"Capture DRM {}:{} (PCI {:?}) does not match or cannot be verified against Vulkan '{name}' (DRM {drm_id:?}, PCI {pci_id:?}). Cross-device capture/encoding is not validated. Ensure compositor.gpu or MOONSHINE_RENDER_NODE identifies a render node whose Vulkan driver exposes DRM or PCI identity. No cross-GPU fallback is attempted.",
			capture.render.0, capture.render.1, capture.pci
		));
	}
	tracing::info!(capture_drm = ?capture.render, pci = ?capture.pci, device_uuid = ?ids.device_uuid, gpu = %name,
		vulkan_video_encode = %encode_status(&context),
		"Verified capture/encode/import GPU identity (same device)");
	Ok(context)
}

/// The DRM render node of `context`'s physical device, for APIs that open
/// the GPU by node (VA-API). `None` when the driver does not report DRM
/// identity (`VK_EXT_physical_device_drm`).
pub(crate) fn render_node(context: &VideoContext) -> Option<std::path::PathBuf> {
	let has_drm = unsafe {
		context
			.instance()
			.enumerate_device_extension_properties(context.physical_device())
	}
	.ok()?
	.iter()
	.any(|ext| unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) } == ash::ext::physical_device_drm::NAME);
	if !has_drm {
		return None;
	}
	let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
	let mut props = vk::PhysicalDeviceProperties2::default().push(&mut drm);
	// SAFETY: the extension is supported and the structures live for the call.
	unsafe {
		context
			.instance()
			.get_physical_device_properties2(context.physical_device(), &mut props);
	}
	if drm.has_render == 0 {
		return None;
	}
	// Resolve the node by device number, not by assuming /dev/dri naming.
	let dir = format!("/sys/dev/char/{}:{}", drm.render_major, drm.render_minor);
	let name = std::fs::read_link(dir).ok()?.file_name()?.to_owned();
	Some(std::path::Path::new("/dev/dri").join(name))
}

/// The version (major, minor, revision) of an AMD GPU's video engine, VCN.
/// `None` for another vendor's GPU, or when the kernel does not tell.
///
/// No Vulkan property names the engine. The kernel lists the GPU's hardware
/// blocks in sysfs (`ip_discovery`), where VCN keeps the name UVD.
pub(crate) fn amd_video_engine(context: &VideoContext) -> Option<(u32, u32, u32)> {
	const AMD: u32 = 0x1002;
	if context.device_properties().vendor_id != AMD {
		return None;
	}
	let node = render_node(context)?;
	video_engine_version(
		&std::path::Path::new("/sys/class/drm")
			.join(node.file_name()?)
			.join("device"),
	)
}

/// The version of the first video engine of the PCI device at `device` in sysfs.
fn video_engine_version(device: &std::path::Path) -> Option<(u32, u32, u32)> {
	let block = device.join("ip_discovery/die/0/UVD/0");
	let number = |name| std::fs::read_to_string(block.join(name)).ok()?.trim().parse().ok();
	Some((number("major")?, number("minor")?, number("revision")?))
}

/// The environment variable Mesa's driver for AMD GPUs reads its options from,
/// and the one that makes the video engine encode each frame as soon as it can.
const AMD_OPTIONS: &str = "AMD_DEBUG";
const AMD_LOW_LATENCY_ENCODE: &str = "lowlatencyenc";
/// The variable before [`request_low_latency_encoding`] changed it.
static INHERITED_AMD_OPTIONS: OnceLock<Option<OsString>> = OnceLock::new();

/// Have VA-API encode on AMD GPUs with low latency, as Vulkan Video does.
///
/// Without a latency target the video engine's firmware spreads its work to
/// save power and takes about three times as long for a frame (9.4 instead of
/// 3.5 ms for HEVC 4K on an RX 9070 XT). Vulkan Video sets the target through
/// its tuning mode; VA-API has no parameter for it, only this option of Mesa's
/// driver since 24.2, which reads it when a GPU is opened. Other drivers and
/// older Mesa versions ignore a name they do not know. What Pyroshine starts gets
/// the variable as it was: see [`restore_driver_options`].
///
/// # Safety
///
/// No other thread runs yet: this changes the process environment.
pub unsafe fn request_low_latency_encoding() {
	let inherited = INHERITED_AMD_OPTIONS.get_or_init(|| std::env::var_os(AMD_OPTIONS));
	// SAFETY: guaranteed by the caller.
	unsafe { std::env::set_var(AMD_OPTIONS, with_low_latency_encode(inherited.as_deref())) };
}

fn with_low_latency_encode(inherited: Option<&OsStr>) -> OsString {
	let mut options = inherited.unwrap_or_default().to_owned();
	// Set already by the user, or by the server for its own child process.
	if options
		.to_string_lossy()
		.split(',')
		.any(|option| option == AMD_LOW_LATENCY_ENCODE)
	{
		return options;
	}
	if !options.is_empty() {
		options.push(",");
	}
	options.push(AMD_LOW_LATENCY_ENCODE);
	options
}

/// The process environment for applications: without what
/// [`request_low_latency_encoding`] changed.
pub(crate) fn inherited_environment() -> impl Iterator<Item = (String, String)> {
	restored(std::env::vars(), INHERITED_AMD_OPTIONS.get().map(Option::as_deref))
}

/// Start `command` with the driver options this process was started with. For
/// every program that is not a part of Pyroshine that encodes, and for
/// Pyroshine's own restart, which would take the change for the user's choice.
pub fn restore_driver_options(command: &mut std::process::Command) {
	if let Some(inherited) = INHERITED_AMD_OPTIONS.get() {
		match inherited {
			Some(options) => command.env(AMD_OPTIONS, options),
			None => command.env_remove(AMD_OPTIONS),
		};
	}
}

/// `variables` with the driver options in `inherited`, if they were changed.
fn restored(
	variables: impl Iterator<Item = (String, String)>,
	inherited: Option<Option<&OsStr>>,
) -> impl Iterator<Item = (String, String)> {
	variables.filter_map(move |(key, value)| match inherited {
		Some(options) if key == AMD_OPTIONS => Some((key, options?.to_str()?.to_owned())),
		_ => Some((key, value)),
	})
}

const ENCODE_CODECS: [(pixelforge::Codec, &str); 3] = [
	(pixelforge::Codec::H264, "H.264"),
	(pixelforge::Codec::H265, "HEVC"),
	(pixelforge::Codec::AV1, "AV1"),
];

/// One line on the context's Vulkan Video encode support: the codecs it can
/// encode, or why none (identical reasons are reported once).
pub(crate) fn encode_status(context: &VideoContext) -> String {
	let supported: Vec<_> = ENCODE_CODECS
		.iter()
		.filter(|(codec, _)| context.supports_encode(*codec))
		.map(|(_, label)| *label)
		.collect();
	let mut unavailable: Vec<(String, Vec<&str>)> = Vec::new();
	for (codec, label) in ENCODE_CODECS {
		let Some(reason) = context.encode_unsupported_reason(codec) else {
			continue;
		};
		match unavailable.iter_mut().find(|(r, _)| r == reason) {
			Some((_, labels)) => labels.push(label),
			None => unavailable.push((reason.to_string(), vec![label])),
		}
	}
	let unavailable = unavailable
		.iter()
		.map(|(reason, labels)| format!("{}: {reason}", labels.join(", ")))
		.collect::<Vec<_>>()
		.join("; ");
	match (supported.is_empty(), unavailable.is_empty()) {
		(true, _) => format!("unavailable ({unavailable})"),
		(false, true) => supported.join(", "),
		(false, false) => format!("{} (not {unavailable})", supported.join(", ")),
	}
}

/// Vulkan format that samples a single-plane DRM fourcc with its channels in
/// RGBA order: the compositor formats both encoder families read directly.
///
/// DRM codes name channels from the most significant bits; Vulkan packed
/// formats likewise, byte formats from the lowest address. X-variants share
/// the layout of their A-counterparts (the alpha is never read).
pub(crate) fn sampled_vk_format(fourcc: u32) -> Option<vk::Format> {
	match fourcc {
		0x3432_4241 | 0x3432_4258 => Some(vk::Format::R8G8B8A8_UNORM), // ABGR/XBGR8888
		0x3432_5241 | 0x3432_5258 => Some(vk::Format::B8G8R8A8_UNORM), // ARGB/XRGB8888
		0x3033_4241 | 0x3033_4258 => Some(vk::Format::A2B10G10R10_UNORM_PACK32), // ABGR/XBGR2101010
		0x3033_5241 | 0x3033_5258 => Some(vk::Format::A2R10G10B10_UNORM_PACK32), // ARGB/XRGB2101010
		0x4834_4241 | 0x4834_4258 => Some(vk::Format::R16G16B16A16_SFLOAT), // ABGR/XBGR16161616F
		_ => None,
	}
}

/// Every fourcc [`sampled_vk_format`] maps.
const SAMPLED_FOURCCS: [u32; 10] = [
	0x3432_4241,
	0x3432_4258,
	0x3432_5241,
	0x3432_5258,
	0x3033_4241,
	0x3033_4258,
	0x3033_5241,
	0x3033_5258,
	0x4834_4241,
	0x4834_4258,
];

/// Image usage both encoder families request for an imported source.
const IMPORT_USAGE: vk::ImageUsageFlags =
	vk::ImageUsageFlags::from_raw(vk::ImageUsageFlags::SAMPLED.as_raw() | vk::ImageUsageFlags::TRANSFER_SRC.as_raw());

/// Maximum number of DRM format modifier planes supported by the Vulkan
/// DMA-BUF import paths (single-BO multi-plane modifiers such as AMD DCC use
/// 2 or 3 planes; keep in sync with `pipeline::dmabuf::MAX_PLANES`).
const MAX_IMPORTABLE_PLANES: u32 = 4;

/// `(fourcc, DRM modifier, expected plane count)` entries the capture device
/// imports as a DMA-BUF image with the encoders' usage.
///
/// A GL renderer can render to modifiers the same GPU's Vulkan driver cannot
/// import: NVIDIA's EGL also offers its compressed block-linear kinds
/// (`0x0300000000e080xx`) and the implicit `DRM_FORMAT_MOD_INVALID`, which
/// `vkGetPhysicalDeviceImageFormatProperties2` rejects. PyroWave checks that
/// before importing and fails on every frame; creating the image anyway (as
/// NVIDIA tolerates) is invalid usage. Capture buffers, direct exports and
/// DMA-BUF overlay layers therefore use only entries listed here, and
/// multi-plane modifiers are admitted only when every plane shares one BO.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ImportableModifiers(Vec<(u32, u64, u32)>);

impl ImportableModifiers {
	/// Query every sampled format's modifiers on `context`'s physical device.
	pub(crate) fn query(context: &VideoContext) -> Self {
		let instance = context.instance();
		let gpu = context.physical_device();
		let mut entries = Vec::new();
		for fourcc in SAMPLED_FOURCCS {
			let Some(format) = sampled_vk_format(fourcc) else {
				continue;
			};
			let mut count = vk::DrmFormatModifierPropertiesListEXT::default();
			let mut properties = vk::FormatProperties2::default().push(&mut count);
			// SAFETY: plain physical-device query.
			unsafe { instance.get_physical_device_format_properties2(gpu, format, &mut properties) };
			let mut modifiers =
				vec![vk::DrmFormatModifierPropertiesEXT::default(); count.drm_format_modifier_count as usize];
			let mut list =
				vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut modifiers);
			let mut properties = vk::FormatProperties2::default().push(&mut list);
			// SAFETY: as above, with an array of the reported size.
			unsafe { instance.get_physical_device_format_properties2(gpu, format, &mut properties) };
			let required = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_SRC;
			for modifier in modifiers.iter().filter(|m| {
				(1..=MAX_IMPORTABLE_PLANES).contains(&m.drm_format_modifier_plane_count)
					&& m.drm_format_modifier_tiling_features.contains(required)
			}) {
				let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
					.drm_format_modifier(modifier.drm_format_modifier)
					.sharing_mode(vk::SharingMode::EXCLUSIVE);
				let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
					.handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
				let info = vk::PhysicalDeviceImageFormatInfo2::default()
					.format(format)
					.ty(vk::ImageType::TYPE_2D)
					.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
					.usage(IMPORT_USAGE)
					.push(&mut external_info)
					.push(&mut modifier_info);
				let mut external = vk::ExternalImageFormatProperties::default();
				let mut result = vk::ImageFormatProperties2::default().push(&mut external);
				// SAFETY: valid input and output chains that live for the call.
				let supported =
					unsafe { instance.get_physical_device_image_format_properties2(gpu, &info, &mut result) };
				if supported.is_ok()
					&& external
						.external_memory_properties
						.external_memory_features
						.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
				{
					entries.push((
						fourcc,
						modifier.drm_format_modifier,
						modifier.drm_format_modifier_plane_count,
					));
				}
			}
		}
		Self(entries)
	}

	pub(crate) fn contains(&self, fourcc: u32, modifier: u64) -> bool {
		self.plane_count(fourcc, modifier).is_some()
	}

	/// Expected DRM modifier plane count if `(fourcc, modifier)` is importable.
	pub(crate) fn plane_count(&self, fourcc: u32, modifier: u64) -> Option<u32> {
		self.0
			.iter()
			.find(|&&(c, m, _)| c == fourcc && m == modifier)
			.map(|&(_, _, planes)| planes)
	}

	pub(crate) fn len(&self) -> usize {
		self.0.len()
	}

	/// The single-plane importable modifiers of `fourcc`, in the driver's order.
	///
	/// Desktop Mode's PipeWire stream (`portal::stream`) negotiates single-plane
	/// DMA-BUFs only, so multi-plane modifiers are excluded here.
	pub(crate) fn modifiers(&self, fourcc: u32) -> Vec<u64> {
		self.0
			.iter()
			.filter(|&&(candidate, _, planes)| candidate == fourcc && planes == 1)
			.map(|&(_, modifier, _)| modifier)
			.collect()
	}

	#[cfg(test)]
	pub(crate) fn from_pairs(pairs: Vec<(u32, u64)>) -> Self {
		Self(pairs.into_iter().map(|(c, m)| (c, m, 1)).collect())
	}

	#[cfg(test)]
	pub(crate) fn from_entries(entries: Vec<(u32, u64, u32)>) -> Self {
		Self(entries)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_low_latency_option_joins_the_users_own() {
		assert_eq!(with_low_latency_encode(None), "lowlatencyenc");
		assert_eq!(with_low_latency_encode(Some(OsStr::new(""))), "lowlatencyenc");
		assert_eq!(
			with_low_latency_encode(Some(OsStr::new("nodcc"))),
			"nodcc,lowlatencyenc"
		);
		assert_eq!(
			with_low_latency_encode(Some(OsStr::new("lowlatencyenc,nodcc"))),
			"lowlatencyenc,nodcc"
		);
	}

	#[test]
	fn applications_get_the_users_driver_options_only() {
		let changed = || {
			[("AMD_DEBUG", "nodcc,lowlatencyenc"), ("HOME", "/home/user")]
				.map(|(key, value)| (key.to_string(), value.to_string()))
				.into_iter()
		};
		let amd = |inherited| {
			let mut variables: std::collections::BTreeMap<_, _> = restored(changed(), inherited).collect();
			assert_eq!(variables.remove("HOME").as_deref(), Some("/home/user"));
			variables.remove("AMD_DEBUG")
		};
		assert_eq!(amd(Some(None)), None, "it was not set");
		assert_eq!(amd(Some(Some(OsStr::new("nodcc")))).as_deref(), Some("nodcc"));
		assert_eq!(amd(None).as_deref(), Some("nodcc,lowlatencyenc"), "nothing was changed");
	}

	#[test]
	fn the_video_engine_version_comes_from_the_kernels_block_list() {
		let device = tempfile::tempdir().unwrap();
		assert_eq!(video_engine_version(device.path()), None, "a kernel without the list");
		let block = device.path().join("ip_discovery/die/0/UVD/0");
		std::fs::create_dir_all(&block).unwrap();
		for (name, value) in [("major", "4\n"), ("minor", "0\n")] {
			std::fs::write(block.join(name), value).unwrap();
		}
		assert_eq!(video_engine_version(device.path()), None, "an incomplete version");
		std::fs::write(block.join("revision"), "2\n").unwrap();
		assert_eq!(video_engine_version(device.path()), Some((4, 0, 2)));
	}

	#[test]
	#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
	fn capture_device_selection_on_gpu() {
		assert!(
			std::env::var_os("MOONSHINE_TEST_GPU").is_some(),
			"set MOONSHINE_TEST_GPU=1"
		);
		let path = std::env::var("MOONSHINE_TEST_RENDER_NODE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
		let file = File::open(path).unwrap();
		// capture_context independently queries and verifies the selected GPU.
		let context = capture_context(&file).unwrap();
		// Streams one after another share the instance (the driver stays loaded).
		let second = capture_context(&file).unwrap();
		assert_eq!(context.instance().handle(), second.instance().handle());
		drop(second);
		assert!(
			[pixelforge::Codec::H264, pixelforge::Codec::H265, pixelforge::Codec::AV1]
				.into_iter()
				.any(|codec| context.supports_encode(codec))
		);
		// An impossible DRM identity cannot silently select the usable adapter.
		let result = VideoContextBuilder::new()
			.device_selector(DeviceSelector {
				drm_render_node: (i64::MAX, i64::MAX),
				pci_bus: None,
			})
			.build();
		let Err(pixelforge::PixelForgeError::NoSuitableDevice(message)) = result else {
			panic!("unknown capture identity must be rejected");
		};
		assert!(message.contains("no other GPU is eligible"));
	}

	#[test]
	#[ignore = "needs a GPU without Vulkan Video encode: MOONSHINE_TEST_UNSUPPORTED_RENDER_NODE=<node>"]
	fn capture_device_without_encode_support_never_falls_back_on_gpu() {
		assert!(
			std::env::var_os("MOONSHINE_TEST_GPU").is_some(),
			"set MOONSHINE_TEST_GPU=1"
		);
		let path = std::env::var("MOONSHINE_TEST_UNSUPPORTED_RENDER_NODE")
			.expect("set MOONSHINE_TEST_UNSUPPORTED_RENDER_NODE");
		let file = File::open(path).unwrap();
		let capture = CaptureIdentity::from_file(&file).unwrap();
		let result = VideoContextBuilder::new()
			.device_selector(DeviceSelector {
				drm_render_node: capture.render,
				pci_bus: capture.pci,
			})
			.build();
		let Err(pixelforge::PixelForgeError::NoSuitableDevice(message)) = result else {
			panic!("the requested non-encoding GPU must not fall back to another adapter");
		};
		assert!(message.contains("no other GPU is eligible"));
		// The capture context accepts it compute-only: verified as the same
		// device (capture_context checks DRM/PCI identity), encoding nothing.
		let context = capture_context(&file).expect("compute-only capture context");
		for (codec, _) in ENCODE_CODECS {
			assert!(!context.supports_encode(codec));
			assert!(context.encode_unsupported_reason(codec).is_some());
		}
		assert!(encode_status(&context).starts_with("unavailable ("));
	}

	#[test]
	fn drm_identity_overrides_enumeration_and_pci_guessing() {
		let capture = CaptureIdentity {
			render: (226, 129),
			pci: Some((0, 3, 0, 0)),
		};
		assert!(!capture.matches(Some((226, 128)), capture.pci));
		assert!(capture.matches(Some((226, 129)), None));
		assert!(capture.matches(None, Some((0, 3, 0, 0))));
		assert!(!capture.matches(None, Some((0, 4, 0, 0))));
		assert!(!capture.matches(None, None));
		assert!(
			!CaptureIdentity {
				render: (226, 129),
				pci: None
			}
			.matches(None, None)
		);
	}
	#[test]
	fn pci_address_includes_domain_and_function() {
		assert_eq!(parse_pci("0001:0a:02.3"), Some((1, 10, 2, 3)));
		assert_eq!(parse_pci("not-pci"), None);
		assert_eq!(parse_pci("0000:03:00.g"), None);
	}
	#[test]
	fn every_sampled_fourcc_maps_and_others_are_rejected() {
		for fourcc in SAMPLED_FOURCCS {
			assert!(sampled_vk_format(fourcc).is_some(), "0x{fourcc:08x}");
		}
		// NV12 and RGB565 are never sampled as RGB.
		assert_eq!(sampled_vk_format(0x3231_564e), None);
		assert_eq!(sampled_vk_format(0x3631_4752), None);
	}

	#[test]
	fn importable_modifiers_match_format_and_modifier_exactly() {
		let importable = ImportableModifiers::from_pairs(vec![(0x3432_4241, 0x0300_0000_0060_6010)]);
		assert!(importable.contains(0x3432_4241, 0x0300_0000_0060_6010));
		// NVIDIA's EGL-only compressed kind and the implicit modifier.
		assert!(!importable.contains(0x3432_4241, 0x0300_0000_00e0_8014));
		assert!(!importable.contains(0x3432_4241, 0x00ff_ffff_ffff_ffff));
		assert!(!importable.contains(0x3432_5258, 0x0300_0000_0060_6010));
	}

	#[test]
	fn regular_files_cannot_masquerade_as_render_nodes() {
		let file = tempfile::tempfile().unwrap();
		assert!(CaptureIdentity::from_file(&file).is_err());
	}
}
