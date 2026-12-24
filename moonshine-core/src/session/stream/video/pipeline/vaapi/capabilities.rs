//! What an entry point of a VA-API driver can encode.

use std::ffi::c_int;

use super::av1;
use super::library::Display;
use super::profile::{Kind, Profile};
use super::recovery;
use super::surface::format_label;
use super::sys::*;
use crate::session::stream::video::pipeline::picture::CodedLimit;

/// The attributes of one profile's entry point.
pub(super) struct Capabilities {
	/// Surface formats (`VA_RT_FORMAT_*`).
	rt_formats: u32,
	/// Rate controls (`VA_RC_*`).
	rate_control: u32,
	/// Headers the driver takes from us (`VA_ENC_PACKED_HEADER_*`).
	packed_headers: u32,
	/// Reference pictures to retain.
	pub max_references: usize,
	/// Codec tools. HEVC: features, block sizes and prediction directions.
	/// AV1: features and their two extensions.
	pub tools: [u32; 3],
}

impl Capabilities {
	pub fn query(display: &Display, profile: &Profile, entrypoint: VAEntrypoint) -> Result<Self, String> {
		let query = |what: &str, types: &[VAConfigAttribType]| attributes(display, profile, entrypoint, what, types);
		let basic = query(
			"config attributes",
			&[
				VAConfigAttribRTFormat,
				VAConfigAttribRateControl,
				VAConfigAttribEncPackedHeaders,
			],
		)?;
		let tools = match profile.kind {
			Kind::H264 => Vec::new(),
			Kind::Hevc => query(
				"codec attributes",
				&[
					VAConfigAttribEncHEVCFeatures,
					VAConfigAttribEncHEVCBlockSizes,
					VAConfigAttribPredictionDirection,
				],
			)?,
			Kind::Av1 => query(
				"codec attributes",
				&[VAConfigAttribEncAV1, VAConfigAttribEncAV1Ext1, VAConfigAttribEncAV1Ext2],
			)?,
		};
		// EncMaxRefFrames bounds the *active list*, which stays at one.
		// We allocate the retained reconstructions ourselves. Four short-term
		// entries fit H.264/HEVC's DPB at every selected level, and both VA
		// picture parameter arrays; no additional prediction references or
		// reorder delay are enabled. Unknown capability keeps one entry.
		let reported = query("reference attributes", &[VAConfigAttribEncMaxRefFrames])
			.ok()
			.map(|values| values[0])
			.filter(|&value| value != VA_ATTRIB_NOT_SUPPORTED);
		let max_references = if reported.is_some_and(|value| value & 0xffff >= 1) && profile.kind != Kind::Av1 {
			recovery::MAX_REFS
		} else {
			1
		};
		tracing::debug!(
			reported_refs = reported,
			retained_refs = max_references,
			"VA-API reference retention"
		);
		Ok(Self {
			rt_formats: basic[0],
			rate_control: basic[1],
			packed_headers: basic[2],
			max_references,
			tools: std::array::from_fn(|index| tools.get(index).copied().unwrap_or(VA_ATTRIB_NOT_SUPPORTED)),
		})
	}

	/// Check that the entry point can encode a stream, and return the headers to send it.
	pub fn packed_headers(&self, profile: &Profile) -> Result<u32, String> {
		let supports = |value: u32, flags: u32| value != VA_ATTRIB_NOT_SUPPORTED && value & flags == flags;
		if !supports(self.rt_formats, profile.rt_format) {
			return Err(format!(
				"{} cannot encode {} surfaces",
				profile.label,
				format_label(profile.convert)
			));
		}
		if !supports(self.rate_control, VA_RC_CBR) {
			return Err(format!("{} has no constant-bitrate rate control", profile.label));
		}
		let required = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE;
		if !supports(self.packed_headers, required) {
			return Err(format!(
				"{} does not take packed sequence and picture headers",
				profile.label
			));
		}
		if profile.kind == Kind::Av1 {
			return Ok(required);
		}
		// Packed slice headers where the driver takes them, as FFmpeg and
		// GStreamer send them: Mesa codes slices only from packed headers.
		Ok(required | (self.packed_headers & VA_ENC_PACKED_HEADER_SLICE))
	}
}

/// The largest picture the entry point codes, if the driver says.
pub(super) fn largest_picture(
	display: &Display,
	profile: &Profile,
	entrypoint: VAEntrypoint,
) -> Result<Option<CodedLimit>, String> {
	let types = [VAConfigAttribMaxPictureWidth, VAConfigAttribMaxPictureHeight];
	let values = attributes(display, profile, entrypoint, "picture size attributes", &types)?;
	if values
		.iter()
		.any(|&value| value == VA_ATTRIB_NOT_SUPPORTED || value == 0)
	{
		return Ok(None);
	}
	let (width, height) = (values[0], values[1]);
	Ok(Some(if profile.kind == Kind::Av1 {
		CodedLimit {
			width: width.min(av1::MAX_TILE_WIDTH),
			height,
			// Our streams are one tile.
			samples: Some(av1::MAX_TILE_AREA.into()),
		}
	} else {
		CodedLimit {
			width,
			height,
			samples: None,
		}
	}))
}

/// The values of `types`.
fn attributes(
	display: &Display,
	profile: &Profile,
	entrypoint: VAEntrypoint,
	what: &str,
	types: &[VAConfigAttribType],
) -> Result<Vec<u32>, String> {
	let mut attributes: Vec<_> = types.iter().map(|&type_| VAConfigAttrib { type_, value: 0 }).collect();
	// SAFETY: valid display and attribute array.
	let status = unsafe {
		(display.va.get_config_attributes)(
			display.raw,
			profile.profile,
			entrypoint,
			attributes.as_mut_ptr(),
			attributes.len() as c_int,
		)
	};
	display.check(status, what).map_err(|e| e.to_string())?;
	Ok(attributes.iter().map(|attribute| attribute.value).collect())
}

/// A constant-bitrate configuration of the entry point.
pub(super) fn create_config(
	display: &Display,
	profile: &Profile,
	entrypoint: VAEntrypoint,
	packed_headers: u32,
) -> Result<VAConfigID, String> {
	let mut attributes = [
		(VAConfigAttribRTFormat, profile.rt_format),
		(VAConfigAttribRateControl, VA_RC_CBR),
		(VAConfigAttribEncPackedHeaders, packed_headers),
	]
	.map(|(type_, value)| VAConfigAttrib { type_, value });
	let mut config = VA_INVALID_ID;
	// SAFETY: valid display, attributes and output.
	let status = unsafe {
		(display.va.create_config)(
			display.raw,
			profile.profile,
			entrypoint,
			attributes.as_mut_ptr(),
			attributes.len() as c_int,
			&mut config,
		)
	};
	display.check(status, "create config").map_err(|e| e.to_string())?;
	Ok(config)
}
