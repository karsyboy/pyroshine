//! Sample formats, channel maps and volumes.

use std::ffi::{CStr, CString};

use pulseaudio::protocol::{self as pulse};

use super::Error;

/// The PCM `FormatInfo` of a stream's sample spec.
pub(super) fn format_info(spec: &pulse::SampleSpec) -> pulse::FormatInfo {
	let mut props = pulse::Props::new();
	props.set(
		pulse::Prop::FormatChannels,
		CString::new(spec.channels.to_string()).unwrap(),
	);
	props.set(
		pulse::Prop::FormatRate,
		CString::new(spec.sample_rate.to_string()).unwrap(),
	);
	pulse::FormatInfo {
		encoding: pulse::FormatEncoding::Pcm,
		props,
	}
}

pub(super) fn is_supported_format(format: pulse::SampleFormat) -> bool {
	matches!(
		format,
		pulse::SampleFormat::U8
			| pulse::SampleFormat::S16Le
			| pulse::SampleFormat::S16Be
			| pulse::SampleFormat::Float32Le
			| pulse::SampleFormat::Float32Be
			| pulse::SampleFormat::S32Le
			| pulse::SampleFormat::S32Be
			| pulse::SampleFormat::S24Le
			| pulse::SampleFormat::S24Be
	)
}

pub(super) fn sample_spec_from_format(f: &pulse::FormatInfo) -> Result<pulse::SampleSpec, Error> {
	let format = f
		.props
		.get(pulse::Prop::FormatSampleFormat)
		.ok_or_else(|| -> Error { "missing sample format".into() })?;
	let rate = f
		.props
		.get(pulse::Prop::FormatRate)
		.ok_or_else(|| -> Error { "missing sample rate".into() })?;
	let channels = f
		.props
		.get(pulse::Prop::FormatChannels)
		.ok_or_else(|| -> Error { "missing channel count".into() })?;

	let format_str = sanitize_prop_str(format)?;
	let format = match format_str {
		"s16le" => pulse::SampleFormat::S16Le,
		"s16be" => pulse::SampleFormat::S16Be,
		"u8" => pulse::SampleFormat::U8,
		"s32le" => pulse::SampleFormat::S32Le,
		"s32be" => pulse::SampleFormat::S32Be,
		"s24le" => pulse::SampleFormat::S24Le,
		"s24be" => pulse::SampleFormat::S24Be,
		"float32le" => pulse::SampleFormat::Float32Le,
		"float32be" => pulse::SampleFormat::Float32Be,
		_ => return Err(format!("unsupported sample format: {format_str:?}").into()),
	};

	let rate = sanitize_prop_str(rate)?
		.parse()
		.map_err(|e| -> Error { format!("invalid sample rate {rate:?}: {e}").into() })?;

	let channels = sanitize_prop_str(channels)?
		.parse()
		.map_err(|e| -> Error { format!("invalid channel count {channels:?}: {e}").into() })?;

	Ok(pulse::SampleSpec {
		format,
		sample_rate: rate,
		channels,
	})
}

fn sanitize_prop_str(b: &[u8]) -> Result<&str, Error> {
	let s = CStr::from_bytes_with_nul(b).map_err(|e| -> Error { format!("invalid string: {e}").into() })?;
	let s = s
		.to_str()
		.map_err(|e| -> Error { format!("invalid utf-8: {e}").into() })?;
	Ok(s.trim_matches('"'))
}

/// PA_CHANNELS_MAX; also the width of the playback buffer's per-frame scratch.
const MAX_STREAM_CHANNELS: u8 = 32;
/// PA_RATE_MAX.
pub(super) const MAX_STREAM_RATE: u32 = 48_000 * 16;

/// Check a stream sample spec (and, for an explicit spec, its channel map)
/// against the ranges PulseAudio itself accepts. A zero channel count or rate
/// would otherwise reach frame-size and resampler division.
pub(super) fn validate_sample_spec(
	spec: &pulse::SampleSpec,
	channel_map: Option<&pulse::ChannelMap>,
) -> Result<(), String> {
	if !is_supported_format(spec.format) {
		return Err(format!("unsupported sample format {:?}", spec.format));
	}
	if !(1..=MAX_STREAM_CHANNELS).contains(&spec.channels) {
		return Err(format!(
			"channel count {} is outside 1..={MAX_STREAM_CHANNELS}",
			spec.channels
		));
	}
	if !(1..=MAX_STREAM_RATE).contains(&spec.sample_rate) {
		return Err(format!(
			"sample rate {} is outside 1..={MAX_STREAM_RATE}",
			spec.sample_rate
		));
	}
	if let Some(map) = channel_map
		&& map.num_channels() != spec.channels
	{
		return Err(format!(
			"channel map has {} channels but the sample spec has {}",
			map.num_channels(),
			spec.channels
		));
	}
	Ok(())
}

/// Convert a PulseAudio `ChannelVolume` to N linear gain values.
/// If the volume has fewer channels than `out_channels`, the last
/// volume value is repeated. If more, only the first `out_channels` are taken.
pub(super) fn cvolume_to_linear(cv: &pulse::ChannelVolume, out_channels: u8) -> Vec<f32> {
	let vols = cv.channels();
	let n = out_channels as usize;
	(0..n)
		.map(|i| {
			if i < vols.len() {
				vols[i].to_linear()
			} else if !vols.is_empty() {
				vols[vols.len() - 1].to_linear()
			} else {
				1.0
			}
		})
		.collect()
}

pub(super) fn linear_to_cvolume(vol: &[f32]) -> pulse::ChannelVolume {
	let mut cv = pulse::ChannelVolume::empty();
	for &v in vol {
		cv.push(pulse::Volume::from_linear(v));
	}
	cv
}
