//! The VA-API profile and surface format of a video format, and the entrypoint\nthat encodes it.

use super::sys::*;
use crate::session::stream::video::pipeline::convert::ConvertFormat;
use crate::session::stream::video::{BitDepth, ChromaFormat, VideoCodec};
use pixelforge::ColorDescription;
use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::library::Display;

/// The VA profile, render-target format and surface fourcc of a format.
pub(super) struct Profile {
	pub(super) profile: VAProfile,
	pub(super) rt_format: u32,
	pub(super) fourcc: u32,
	pub(super) convert: ConvertFormat,
	pub(super) kind: Kind,
	pub(super) label: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
	H264,
	Hevc,
	Av1,
}

pub(super) fn profile(codec: VideoCodec, chroma: ChromaFormat, depth: BitDepth) -> Result<Profile, String> {
	let profile = |profile, rt_format, fourcc, convert, kind, label| Profile {
		profile,
		rt_format,
		fourcc,
		convert,
		kind,
		label,
	};
	Ok(match (codec, chroma, depth) {
		(VideoCodec::H264, ChromaFormat::Yuv420, BitDepth::Eight) => profile(
			VAProfileH264High,
			VA_RT_FORMAT_YUV420,
			VA_FOURCC_NV12,
			ConvertFormat::Nv12,
			Kind::H264,
			"H.264 High",
		),
		(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Eight) => profile(
			VAProfileHEVCMain,
			VA_RT_FORMAT_YUV420,
			VA_FOURCC_NV12,
			ConvertFormat::Nv12,
			Kind::Hevc,
			"HEVC Main",
		),
		(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Ten) => profile(
			VAProfileHEVCMain10,
			VA_RT_FORMAT_YUV420_10,
			VA_FOURCC_P010,
			ConvertFormat::P010,
			Kind::Hevc,
			"HEVC Main 10",
		),
		(VideoCodec::Hevc, ChromaFormat::Yuv444, BitDepth::Eight) => profile(
			VAProfileHEVCMain444,
			VA_RT_FORMAT_YUV444,
			VA_FOURCC_XYUV,
			ConvertFormat::Xyuv,
			Kind::Hevc,
			"HEVC Main 4:4:4",
		),
		(VideoCodec::Hevc, ChromaFormat::Yuv444, BitDepth::Ten) => profile(
			VAProfileHEVCMain444_10,
			VA_RT_FORMAT_YUV444_10,
			VA_FOURCC_Y410,
			ConvertFormat::Y410,
			Kind::Hevc,
			"HEVC Main 4:4:4 10",
		),
		(VideoCodec::Av1, ChromaFormat::Yuv420, BitDepth::Eight) => profile(
			VAProfileAV1Profile0,
			VA_RT_FORMAT_YUV420,
			VA_FOURCC_NV12,
			ConvertFormat::Nv12,
			Kind::Av1,
			"AV1 Main",
		),
		(VideoCodec::Av1, ChromaFormat::Yuv420, BitDepth::Ten) => profile(
			VAProfileAV1Profile0,
			VA_RT_FORMAT_YUV420_10,
			VA_FOURCC_P010,
			ConvertFormat::P010,
			Kind::Av1,
			"AV1 Main 10",
		),
		(VideoCodec::Av1, ..) => return Err("VA-API AV1 encodes 4:2:0 only".into()),
		(VideoCodec::H264, ..) => return Err("VA-API H.264 encodes 4:2:0 8-bit only".into()),
		_ => return Err(format!("{codec} is not a VA-API codec")),
	})
}

/// The encode entry points the driver lists for `profile`.
pub(super) fn listed_entrypoints(display: &Display, profile: VAProfile) -> Vec<VAEntrypoint> {
	let va = display.va;
	// SAFETY: valid display.
	let max = unsafe { (va.max_num_entrypoints)(display.raw) }.max(0) as usize;
	let mut entrypoints = vec![0 as VAEntrypoint; max];
	let mut count: c_int = 0;
	// SAFETY: the array holds `max` entries.
	let status = unsafe { (va.query_config_entrypoints)(display.raw, profile, entrypoints.as_mut_ptr(), &mut count) };
	if status as u32 != VA_STATUS_SUCCESS {
		return Vec::new();
	}
	entrypoints.truncate(count.max(0) as usize);
	entrypoints
}

/// The encode entry points to try, in order: low-power (fixed-function)
/// first, which keeps encoding off the 3D engine on Intel Gen12, then the
/// slice encoder. Intel GPUs before Meteor Lake list both, and low-power rate
/// control needs HuC firmware a host may lack, so an unusable low-power
/// encoder must not hide a working slice encoder. An entry point the startup
/// probe verified by encoding a frame goes first.
pub(super) fn entrypoint_order(listed: &[VAEntrypoint], verified: Option<VAEntrypoint>) -> Vec<VAEntrypoint> {
	let mut order: Vec<VAEntrypoint> = [VAEntrypointEncSliceLP, VAEntrypointEncSlice]
		.into_iter()
		.filter(|entrypoint| listed.contains(entrypoint))
		.collect();
	if let Some(position) = verified.and_then(|verified| order.iter().position(|&e| e == verified)) {
		let verified = order.remove(position);
		order.insert(0, verified);
	}
	order
}

pub(super) fn entrypoint_label(entrypoint: VAEntrypoint) -> &'static str {
	if entrypoint == VAEntrypointEncSliceLP {
		"low-power"
	} else {
		"slice"
	}
}

/// Entry points the startup probe encoded a frame with, per render node,
/// profile and color description.
type VerifiedEntryPoint = (PathBuf, VAProfile, ColorDescription, VAEntrypoint);
static VERIFIED: Mutex<Vec<VerifiedEntryPoint>> = Mutex::new(Vec::new());

/// The entry point the startup probe verified for `color`.
///
/// The probe does not encode every color (Rec.601, full-range H.264). Such a
/// stream uses the entry point that encoded another color with its profile:
/// whether low-power encoding works is a property of the driver and profile.
pub(super) fn verified_entrypoint(node: &Path, profile: VAProfile, color: ColorDescription) -> Option<VAEntrypoint> {
	let verified = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
	let of_profile = |exact: bool| {
		verified
			.iter()
			.rev()
			.find(|(n, p, c, _)| n == node && *p == profile && (!exact || *c == color))
			.map(|(.., entrypoint)| *entrypoint)
	};
	of_profile(true).or_else(|| of_profile(false))
}

pub(super) fn remember_verified(node: &Path, profile: VAProfile, color: ColorDescription, entrypoint: VAEntrypoint) {
	let mut verified = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
	verified.retain(|(n, p, c, _)| !(n == node && *p == profile && *c == color));
	verified.push((node.to_path_buf(), profile, color, entrypoint));
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Rec.601 is never probed. Its stream must not try low-power encoding
	/// first where the probe found that only slice encoding works.
	#[test]
	fn an_unprobed_color_uses_the_entry_point_verified_for_its_profile() {
		let node = Path::new("/dev/dri/test-an-unprobed-color");
		let (probed, unprobed) = (ColorDescription::bt709(), ColorDescription::bt601());
		assert_eq!(verified_entrypoint(node, VAProfileHEVCMain, probed), None);
		remember_verified(node, VAProfileHEVCMain, probed, VAEntrypointEncSlice);
		assert_eq!(
			verified_entrypoint(node, VAProfileHEVCMain, unprobed),
			Some(VAEntrypointEncSlice)
		);
		// A color that was probed keeps its own answer.
		remember_verified(node, VAProfileHEVCMain, unprobed, VAEntrypointEncSliceLP);
		assert_eq!(
			verified_entrypoint(node, VAProfileHEVCMain, probed),
			Some(VAEntrypointEncSlice)
		);
		assert_eq!(
			verified_entrypoint(node, VAProfileHEVCMain, unprobed),
			Some(VAEntrypointEncSliceLP)
		);
		// Another profile or node has none.
		assert_eq!(verified_entrypoint(node, VAProfileHEVCMain + 1, probed), None);
		assert_eq!(
			verified_entrypoint(Path::new("/dev/dri/test-another-node"), VAProfileHEVCMain, probed),
			None
		);
	}
}
