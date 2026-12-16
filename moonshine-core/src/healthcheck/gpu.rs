//! The render node, EGL, Vulkan and DMA-BUF checks.

use ash::vk::TaggedStructure;
use pixelforge::VideoContext;
use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::host::group_name_of;
use super::report::HealthReport;

pub(super) fn check_render_nodes(report: &mut HealthReport, _gpu_config: &Option<String>) -> Option<PathBuf> {
	let start = Instant::now();
	let dri = Path::new("/dev/dri");
	if !dri.exists() {
		report.add_failed(
			"Render nodes",
			"  No /dev/dri directory found.\n  Ensure the GPU kernel DRM driver is loaded and /dev/dri exists.\n  Ubuntu: `sudo ubuntu-drivers autoinstall` (or install matching kernel/firmware)\n  Fedora: `sudo dnf install mesa-dri-drivers`\n  Arch: `sudo pacman -S mesa`".into(),
			start.elapsed().as_millis() as u64,
		);
		return None;
	}

	let mut entries: Vec<_> = match std::fs::read_dir(dri) {
		Ok(e) => e
			.filter_map(|e| e.ok())
			.filter(|e| {
				e.file_name()
					.to_str()
					.map(|n| n.starts_with("renderD"))
					.unwrap_or(false)
			})
			.collect(),
		Err(e) => {
			report.add_failed(
				"Render nodes",
				format!("  Cannot read /dev/dri: {e}\n  Check directory permissions."),
				start.elapsed().as_millis() as u64,
			);
			return None;
		},
	};

	entries.sort_by_key(|e| e.file_name());

	if entries.is_empty() {
		report.add_failed(
			"Render nodes",
			"  No render nodes found in /dev/dri.\n  Install GPU drivers with render node support.\n  Ubuntu: `sudo ubuntu-drivers autoinstall`\n  Fedora: `sudo dnf install mesa-dri-drivers`\n  Arch: `sudo pacman -S mesa`".into(),
			start.elapsed().as_millis() as u64,
		);
		return None;
	}

	let names: Vec<String> = entries
		.iter()
		.map(|e| e.file_name().to_string_lossy().into_owned())
		.collect();
	report.add_passed("Render nodes", names.join(", "), start.elapsed().as_millis() as u64);

	Some(entries[0].path())
}

pub(super) fn check_render_node_open(report: &mut HealthReport, gpu_config: &Option<String>) -> Option<PathBuf> {
	let start = Instant::now();
	let node = match find_render_node(gpu_config) {
		Ok(n) => n,
		Err(e) => {
			// No diagnostic fallback: even --no-health-check must not advertise
			// an unrelated GPU when the runtime selection cannot be resolved.
			report.add_failed(
				"GPU config",
				format!("  Cannot resolve capture render node: {e}"),
				start.elapsed().as_millis() as u64,
			);
			return None;
		},
	};

	match std::fs::OpenOptions::new().read(true).write(true).open(&node) {
		Ok(_fd) => {
			let group = group_name_of(&node);
			report.add_passed(
				"Render access",
				format!("{} (owned by group '{group}')", node.display()),
				start.elapsed().as_millis() as u64,
			);
			Some(node)
		},
		Err(e) => {
			let group = group_name_of(&node);
			report.add_failed(
				"Render access",
				format!(
					"  Cannot open {}: {e}\n  The node is owned by group '{group}'.\n  Add your user to this group: `sudo usermod -aG {group} $USER`\n  Then log out and back in, or use systemd service with SupplementaryGroups={group}.",
					node.display(),
				),
				start.elapsed().as_millis() as u64,
			);
			None
		},
	}
}

pub(super) fn check_egl(report: &mut HealthReport, node: Option<&PathBuf>) -> Option<(String, bool, Vec<String>)> {
	let start = Instant::now();
	let node = node?;

	let render_fd = match std::fs::OpenOptions::new().read(true).write(true).open(node) {
		Ok(fd) => fd,
		Err(e) => {
			report.add_failed(
				"EGL/GLES",
				format!("  Cannot open render node for EGL probe: {e}"),
				start.elapsed().as_millis() as u64,
			);
			return None;
		},
	};

	let gbm_device = match smithay::backend::allocator::gbm::GbmDevice::new(render_fd) {
		Ok(d) => d,
		Err(e) => {
			report.add_failed(
				"EGL/GLES",
				format!(
					"  Failed to create GBM device: {e}\n  libgbm is required for GPU rendering.\n  Ubuntu: `sudo apt install libgbm1`\n  Fedora: `sudo dnf install mesa-libgbm`\n  Arch: `sudo pacman -S mesa`"
				),
				start.elapsed().as_millis() as u64,
			);
			return None;
		},
	};

	let egl_display = match unsafe { smithay::backend::egl::EGLDisplay::new(gbm_device) } {
		Ok(d) => d,
		Err(e) => {
			report.add_failed(
				"EGL/GLES",
				format!(
					"  Failed to create EGL display: {e}\n  GPU drivers may be missing or incomplete.\n  Ubuntu: `sudo ubuntu-drivers autoinstall`\n  Fedora: `sudo dnf install mesa-libEGL`\n  Arch: `sudo pacman -S mesa`"
				),
				start.elapsed().as_millis() as u64,
			);
			return None;
		},
	};

	let egl_context = match smithay::backend::egl::EGLContext::new(&egl_display) {
		Ok(c) => c,
		Err(e) => {
			report.add_failed(
				"EGL/GLES",
				format!("  Failed to create EGL context: {e}\n  GPU does not support the required OpenGL ES features."),
				start.elapsed().as_millis() as u64,
			);
			return None;
		},
	};

	let render_formats = egl_context.dmabuf_render_formats();
	let mut format_names: Vec<String> = render_formats.iter().map(|f| format!("{:?}", f.code)).collect();
	format_names.sort();
	format_names.dedup();
	let hdr_supported = render_formats.iter().any(|f| {
		matches!(
			f.code,
			smithay::backend::allocator::Fourcc::Abgr2101010 | smithay::backend::allocator::Fourcc::Abgr16161616f
		)
	});

	// Try to derive a GPU name from the render node's uevent DRIVER= field,
	// falling back to the render node path when unavailable.
	let gpu_name = node
		.file_name()
		.and_then(|n| n.to_str())
		.map(|name| Path::new("/sys/class/drm").join(name).join("device/uevent"))
		.and_then(|uevent| std::fs::read_to_string(&uevent).ok())
		.and_then(|uevent| {
			uevent
				.lines()
				.find_map(|line| line.strip_prefix("DRIVER=").map(|d| d.to_string()))
		})
		.unwrap_or_else(|| node.display().to_string());

	let msg = if hdr_supported {
		format!("{gpu_name} (HDR-capable, formats: {})", format_names.join(", "))
	} else {
		format!("{gpu_name} (SDR-only, formats: {})", format_names.join(", "))
	};

	report.add_passed("EGL/GLES", msg, start.elapsed().as_millis() as u64);
	Some((gpu_name, hdr_supported, format_names))
}

pub(super) fn check_vulkan(report: &mut HealthReport, node: Option<&PathBuf>) -> Option<VideoContext> {
	let start = Instant::now();
	let context = node
		.ok_or_else(|| "No usable configured capture render node/EGL path".to_string())
		.and_then(|node| {
			let file = std::fs::OpenOptions::new()
				.read(true)
				.write(true)
				.open(node)
				.map_err(|e| format!("Cannot open {}: {e}", node.display()))?;
			crate::gpu::capture_context(&file)
		});
	match context {
		Ok(ctx) => {
			let props = ctx.device_properties();
			let device_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
				.to_string_lossy()
				.to_string();
			let api_version = props.api_version;
			let driver = vulkan_driver(&ctx);
			let encode = crate::gpu::encode_status(&ctx);
			let msg = format!(
				"{device_name}, {driver}, Vulkan {}.{}.{}\n  Vulkan Video encode: {encode}",
				vk_version_major(api_version),
				vk_version_minor(api_version),
				vk_version_patch(api_version),
			);
			report.gpu.driver = driver;
			report.gpu.vulkan_video_encode = encode;
			report.add_passed("Vulkan", msg, start.elapsed().as_millis() as u64);
			Some(ctx)
		},
		Err(e) => {
			let msg = format!(
				"  Failed to initialize Vulkan: {e}\n  Ensure the Vulkan driver for this GPU is installed (Mesa RADV or ANV, or NVIDIA's).\n  Ubuntu: `sudo apt install mesa-vulkan-drivers` (or the NVIDIA driver)\n  Fedora: `sudo dnf install vulkan-loader mesa-vulkan-drivers`\n  Arch: `sudo pacman -S vulkan-icd-loader vulkan-radeon` (AMD) or `vulkan-intel` (Intel)"
			);
			report.add_failed("Vulkan", msg, start.elapsed().as_millis() as u64);
			None
		},
	}
}

/// `driverName driverInfo` of the context's device, e.g. `radv Mesa 26.2.4`.
fn vulkan_driver(ctx: &VideoContext) -> String {
	let mut driver = ash::vk::PhysicalDeviceDriverProperties::default();
	let mut properties = ash::vk::PhysicalDeviceProperties2::default().push(&mut driver);
	// SAFETY: core Vulkan 1.2 query on the context's live physical device.
	unsafe {
		ctx.instance()
			.get_physical_device_properties2(ctx.physical_device(), &mut properties);
	}
	let name = driver
		.driver_name_as_c_str()
		.map(CStr::to_string_lossy)
		.unwrap_or_default();
	let info = driver
		.driver_info_as_c_str()
		.map(CStr::to_string_lossy)
		.unwrap_or_default();
	format!("{name} {info}").trim().to_string()
}

pub(super) fn check_dmabuf(report: &mut HealthReport, context: Option<&VideoContext>) -> bool {
	let start = Instant::now();
	let ctx = match context {
		Some(c) => c,
		None => {
			report.add_failed(
				"DMA-BUF",
				"  Skipped (Vulkan check failed).".into(),
				start.elapsed().as_millis() as u64,
			);
			return false;
		},
	};

	let instance = ctx.instance();
	let physical_device = ctx.physical_device();

	let extensions = match unsafe { instance.enumerate_device_extension_properties(physical_device) } {
		Ok(exts) => exts,
		Err(e) => {
			report.add_failed(
				"DMA-BUF",
				format!("  Failed to enumerate Vulkan device extensions: {e}"),
				start.elapsed().as_millis() as u64,
			);
			return false;
		},
	};

	let has_ext = |name: &CStr| -> bool {
		extensions.iter().any(|ext| {
			let ext_name = unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) };
			ext_name == name
		})
	};

	let has_ext_mem_fd = has_ext(ash::khr::external_memory_fd::NAME);
	let has_drm_mod = has_ext(ash::ext::image_drm_format_modifier::NAME);

	if has_ext_mem_fd && has_drm_mod {
		report.add_passed(
			"DMA-BUF",
			"VK_KHR_external_memory_fd, VK_EXT_image_drm_format_modifier".into(),
			start.elapsed().as_millis() as u64,
		);
		true
	} else {
		let mut missing = Vec::new();
		if !has_ext_mem_fd {
			missing.push("VK_KHR_external_memory_fd");
		}
		if !has_drm_mod {
			missing.push("VK_EXT_image_drm_format_modifier");
		}
		report.add_failed(
			"DMA-BUF",
			format!(
				"  Missing extensions: {}\n  DMA-BUF import is required for zero-copy video encoding.\n  Update GPU drivers to the latest version.",
				missing.join(", ")
			),
			start.elapsed().as_millis() as u64,
		);
		false
	}
}

fn vk_version_major(v: u32) -> u32 {
	v >> 22
}

fn vk_version_minor(v: u32) -> u32 {
	(v >> 12) & 0x3ff
}

fn vk_version_patch(v: u32) -> u32 {
	v & 0xfff
}

// ---------------------------------------------------------------------------
// Shared utility: find the appropriate DRM render node
// ---------------------------------------------------------------------------

/// Find the appropriate DRM render node, respecting GPU config and env override.
pub(crate) fn find_render_node(gpu_config: &Option<String>) -> Result<PathBuf, String> {
	if let Ok(node) = std::env::var("MOONSHINE_RENDER_NODE") {
		return Ok(PathBuf::from(node));
	}

	find_render_node_without_override(gpu_config)
}

/// Desktop selection must never inherit the Game Mode environment override.
pub(crate) fn find_render_node_without_override(gpu_config: &Option<String>) -> Result<PathBuf, String> {
	let dri_path = Path::new("/dev/dri");
	if !dri_path.exists() {
		return Err("No /dev/dri directory found".to_string());
	}

	let mut entries: Vec<_> = std::fs::read_dir(dri_path)
		.map_err(|e| format!("Failed to read /dev/dri: {e}"))?
		.filter_map(|entry| entry.ok())
		.filter(|entry| {
			entry
				.file_name()
				.to_str()
				.map(|name| name.starts_with("renderD"))
				.unwrap_or(false)
		})
		.collect();

	entries.sort_by_key(|e| e.file_name());

	if entries.is_empty() {
		return Err("No render node found in /dev/dri".to_string());
	}

	let get_device_info = |entry: &std::fs::DirEntry| -> Option<(String, String)> {
		let file_name = entry.file_name();
		let name = file_name.to_str()?;
		let device_path = Path::new("/sys/class/drm").join(name).join("device/uevent");
		let content = std::fs::read_to_string(device_path).ok()?;
		Some((name.to_string(), content))
	};

	if let Some(config_str) = gpu_config {
		let path = Path::new(config_str);
		if path.is_absolute() {
			if path.exists() {
				return Ok(path.to_path_buf());
			}
			return Err(format!("Configured GPU path does not exist: {config_str}"));
		}

		for entry in &entries {
			if let Some((name, uevent)) = get_device_info(entry) {
				if name == *config_str {
					return Ok(entry.path());
				}
				if uevent.to_lowercase().contains(&config_str.to_lowercase()) {
					return Ok(entry.path());
				}
			}
		}

		return Err(format!("No GPU found matching configuration: {config_str}"));
	}

	let mut best_node = None;
	let mut best_score: i32 = -1;

	for entry in &entries {
		let score = if let Some((_, uevent)) = get_device_info(entry) {
			if uevent.contains("PCI_ID=10DE") {
				100
			} else if uevent.contains("PCI_ID=1002") {
				50
			} else {
				0
			}
		} else {
			0
		};

		if score > best_score {
			best_score = score;
			best_node = Some(entry.path());
		}
	}

	Ok(best_node.unwrap_or_else(|| entries[0].path()))
}
