//! The sample format of every stream here: interleaved 32-bit floats at
//! [`CAPTURE_SAMPLE_RATE`], with a speaker position for each channel.

use pipewire::spa;
use spa::sys::*;

use crate::session::stream::audio::{AudioChannels, CAPTURE_SAMPLE_RATE};

pub(in crate::session::stream::audio) const MONO: &[u32] = &[SPA_AUDIO_CHANNEL_MONO];

/// The speakers of a layout, in the channel order of the Opus and GameStream layouts.
pub(in crate::session::stream::audio) fn positions(channels: AudioChannels) -> &'static [u32] {
	const SPEAKERS: &[u32] = &[
		SPA_AUDIO_CHANNEL_FL,
		SPA_AUDIO_CHANNEL_FR,
		SPA_AUDIO_CHANNEL_FC,
		SPA_AUDIO_CHANNEL_LFE,
		SPA_AUDIO_CHANNEL_RL,
		SPA_AUDIO_CHANNEL_RR,
		SPA_AUDIO_CHANNEL_SL,
		SPA_AUDIO_CHANNEL_SR,
		SPA_AUDIO_CHANNEL_TFL,
		SPA_AUDIO_CHANNEL_TFR,
		SPA_AUDIO_CHANNEL_TRL,
		SPA_AUDIO_CHANNEL_TRR,
	];
	&SPEAKERS[..channels as usize]
}

/// The `audio.position` property of a layout.
pub(super) fn position_names(channels: AudioChannels) -> &'static str {
	match channels {
		AudioChannels::Stereo => "FL,FR",
		AudioChannels::Surround51 => "FL,FR,FC,LFE,RL,RR",
		AudioChannels::Surround71 => "FL,FR,FC,LFE,RL,RR,SL,SR",
		AudioChannels::Surround714 => "FL,FR,FC,LFE,RL,RR,SL,SR,TFL,TFR,TRL,TRR",
	}
}

/// The format parameter for a stream with these speakers.
pub(in crate::session::stream::audio) fn format_pod(positions: &[u32]) -> Vec<u8> {
	let mut info = spa::param::audio::AudioInfoRaw::new();
	info.set_format(spa::param::audio::AudioFormat::F32LE);
	info.set_rate(CAPTURE_SAMPLE_RATE);
	info.set_channels(positions.len() as u32);
	let mut position = [0; spa::param::audio::MAX_CHANNELS];
	position[..positions.len()].copy_from_slice(positions);
	info.set_position(position);
	spa::pod::serialize::PodSerializer::serialize(
		std::io::Cursor::new(Vec::new()),
		&spa::pod::Value::Object(spa::pod::Object {
			type_: SPA_TYPE_OBJECT_Format,
			id: SPA_PARAM_EnumFormat,
			properties: info.into(),
		}),
	)
	.expect("serializing a well-formed pod")
	.0
	.into_inner()
}

/// The samples in a stream's buffer.
pub(in crate::session::stream::audio) fn samples(data: &mut spa::buffer::Data) -> impl Iterator<Item = f32> + '_ {
	let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
	let bytes = data
		.data()
		.and_then(|bytes| bytes.get(offset..offset.checked_add(size)?))
		.unwrap_or_default();
	bytes.as_chunks::<4>().0.iter().map(|bytes| f32::from_le_bytes(*bytes))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn layouts_match_the_opus_channel_order() {
		for channels in [
			AudioChannels::Stereo,
			AudioChannels::Surround51,
			AudioChannels::Surround71,
			AudioChannels::Surround714,
		] {
			assert_eq!(positions(channels).len(), channels as usize);
			assert_eq!(position_names(channels).split(',').count(), channels as usize);
		}
		assert_eq!(positions(AudioChannels::Surround51)[3], SPA_AUDIO_CHANNEL_LFE);
		assert_eq!(positions(AudioChannels::Surround71)[7], SPA_AUDIO_CHANNEL_SR);
	}
}
