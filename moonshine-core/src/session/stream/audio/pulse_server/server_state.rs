//! The virtual devices clients see: one sink, and the microphone's source.

use std::ffi::CString;

use pulseaudio::protocol::{self as pulse};

use super::client::Shares;
use super::format::linear_to_cvolume;
use super::{CAPTURE_SAMPLE_RATE, record};
use crate::session::stream::audio::buffer::output_positions;

pub(super) const SINK_NAME: &std::ffi::CStr = c"moonshine";

pub(super) struct ServerState {
	pub(super) server_info: pulse::ServerInfo,
	pub(super) sink: pulse::SinkInfo,
	pub(super) default_format_info: pulse::FormatInfo,
	pub(super) next_playback_channel_index: u32,
	pub(super) next_stream_index: u32,
	pub(super) sink_volume: Vec<f32>,
	pub(super) sink_muted: bool,
	pub(super) capture_spec: pulse::SampleSpec,
	/// The microphone source, when the microphone is on.
	source: Option<pulse::SourceInfo>,
	pub(super) next_record_channel_index: u32,
	pub(super) source_volume: f32,
	pub(super) source_muted: bool,
	/// Source frames per clock tick.
	pub(super) tick_frames: usize,
	/// What the clients hold, but for the one that is served.
	pub(super) others: Shares,
}

fn capture_spec(channels: u8) -> pulse::SampleSpec {
	pulse::SampleSpec {
		format: pulse::SampleFormat::Float32Le,
		channels,
		sample_rate: CAPTURE_SAMPLE_RATE,
	}
}

/// The sink's channel map for a negotiated channel count; playback streams are
/// routed to these positions (see [`output_positions`]).
pub(in crate::session::stream::audio) fn sink_channel_map(channels: u8) -> pulse::ChannelMap {
	pulse::ChannelMap::new(output_positions(channels as usize).iter().copied())
}

/// [`sink_channel_map`] in PulseAudio's `pa_channel_map_snprint` notation.
pub(super) fn sink_channel_map_names(channels: u8) -> &'static str {
	match channels {
		6 => "front-left,front-right,front-center,lfe,rear-left,rear-right",
		8 => "front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right",
		12 => {
			"front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right,\
			 top-front-left,top-front-right,top-rear-left,top-rear-right"
		},
		_ => "front-left,front-right",
	}
}

/// The capture format in the notation clients receive.
fn capture_format_info(channels: u8) -> pulse::FormatInfo {
	let text = |value: String| CString::new(value).expect("no NUL in a format property");
	let mut props = pulse::Props::new();
	props.set(pulse::Prop::FormatChannels, text(channels.to_string()));
	props.set(
		pulse::Prop::FormatChannelMap,
		text(sink_channel_map_names(channels).to_string()),
	);
	props.set(pulse::Prop::FormatSampleFormat, text("float32le".to_string()));
	props.set(pulse::Prop::FormatRate, text(CAPTURE_SAMPLE_RATE.to_string()));
	pulse::FormatInfo {
		encoding: pulse::FormatEncoding::Pcm,
		props,
	}
}

impl ServerState {
	pub(super) fn new(channels: u8, microphone: bool, tick_frames: usize) -> Self {
		let port_name = match channels {
			6 => c"Surround 5.1 Output",
			8 => c"Surround 7.1 Output",
			12 => c"Surround 7.1.4 Output",
			_ => c"Stereo Output",
		};
		let mut sink = pulse::SinkInfo::new_dummy(1);
		sink.name = SINK_NAME.to_owned();
		sink.description = Some(c"Moonshine virtual output".to_owned());
		sink.ports[0].name = port_name.to_owned();
		sink.ports[0].port_type = pulse::port_info::PortType::Network;
		sink.ports[0].description = Some(c"virtual output".to_owned());
		let source_name = if microphone { record::SOURCE_NAME } else { "" };
		let server_info = pulse::ServerInfo {
			server_name: Some(c"Moonshine".to_owned()),
			server_version: Some(CString::new(env!("CARGO_PKG_VERSION")).unwrap()),
			host_name: Some(c"moonshine".to_owned()),
			default_sink_name: Some(SINK_NAME.to_owned()),
			default_source_name: Some(CString::new(source_name).unwrap()),
			..Default::default()
		};
		let mut state = Self {
			server_info,
			sink,
			default_format_info: capture_format_info(channels),
			next_playback_channel_index: 0,
			next_stream_index: 0,
			sink_volume: Vec::new(),
			sink_muted: false,
			capture_spec: capture_spec(channels),
			source: microphone.then(record::source_info),
			next_record_channel_index: 0,
			source_volume: 1.0,
			source_muted: false,
			tick_frames,
			others: Shares::default(),
		};
		state.set_channels(channels);
		state
	}

	pub(super) fn channels(&self) -> u8 {
		self.capture_spec.channels
	}

	/// Describe the sink with another channel layout, at full volume.
	pub(super) fn set_channels(&mut self, channels: u8) {
		let channel_map = sink_channel_map(channels);
		self.capture_spec = capture_spec(channels);
		self.default_format_info = capture_format_info(channels);
		self.sink_volume = vec![1.0; channels as usize];
		self.server_info.sample_spec = self.capture_spec;
		self.server_info.channel_map = channel_map;
		self.sink.sample_spec = self.capture_spec;
		self.sink.channel_map = channel_map;
		self.sink.cvolume = pulse::ChannelVolume::norm(channels);
		self.sink.formats[0] = self.default_format_info.clone();
	}

	/// The microphone source as it is now, when the microphone is on.
	pub(super) fn source(&self) -> Option<pulse::SourceInfo> {
		let mut source = self.source.clone()?;
		source.muted = self.source_muted;
		source.cvolume = linear_to_cvolume(&[self.source_volume]);
		Some(source)
	}

	/// An unused stream index. Playback and record streams share them.
	pub(super) fn take_stream_index(&mut self) -> u32 {
		let index = self.next_stream_index;
		self.next_stream_index += 1;
		index
	}
}
