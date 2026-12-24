//! The session's sink: what applications play into.
//!
//! It is a stream that is also the driver of its graph: [`Sink::cycle`] runs
//! one cycle, in which every linked application gives [`CYCLE_FRAMES`], and
//! PipeWire hands back their mix. The session has a single clock that way, as
//! with a sound card, and nothing is buffered between the applications and the
//! encoder.
//!
//! Each layout has a sink of its own, which stays until the session ends (see
//! [`super::Server`]).

use pipewire as pw;

use super::CYCLE_FRAMES;
use super::format::{format_pod, position_names, positions, samples};
use crate::session::stream::audio::{AudioChannels, CAPTURE_SAMPLE_RATE};

/// The node name of a layout's sink, and what a volume mixer shows. Applications
/// may have remembered `moonshine`.
fn identity(channels: AudioChannels) -> (&'static str, &'static str) {
	match channels {
		AudioChannels::Stereo => ("moonshine", "Pyroshine"),
		AudioChannels::Surround51 => ("moonshine-51", "Pyroshine 5.1"),
		AudioChannels::Surround71 => ("moonshine-71", "Pyroshine 7.1"),
		AudioChannels::Surround714 => ("moonshine-714", "Pyroshine 7.1.4"),
	}
}

pub(super) struct Sink {
	_listener: pw::stream::StreamListener<Vec<f32>>,
	stream: pw::stream::StreamRc,
	name: &'static str,
	pub channels: AudioChannels,
}

impl Sink {
	/// `mixed` gets each cycle's interleaved mix.
	pub fn new(
		core: pw::core::CoreRc,
		channels: AudioChannels,
		mut mixed: impl FnMut(&[f32]) + 'static,
	) -> Result<Self, pw::Error> {
		let (name, description) = identity(channels);
		let properties = pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_CLASS => "Audio/Sink",
			*pw::keys::NODE_NAME => name,
			*pw::keys::NODE_DESCRIPTION => description,
			*pw::keys::AUDIO_CHANNELS => (channels as u8).to_string(),
			"audio.position" => position_names(channels),
			*pw::keys::NODE_LATENCY => format!("{CYCLE_FRAMES}/{CAPTURE_SAMPLE_RATE}"),
			"node.force-quantum" => CYCLE_FRAMES.to_string(),
			"node.force-rate" => CAPTURE_SAMPLE_RATE.to_string(),
			// Above PipeWire's own timers, so that it drives what is linked to it.
			"priority.driver" => "30000",
			"priority.session" => "2000",
		};
		let stream = pw::stream::StreamRc::new(core, name, properties)?;
		let listener = stream
			.add_local_listener_with_user_data(Vec::new())
			.state_changed(|_, _, old, new| tracing::debug!(?old, ?new, "Session sink state"))
			.process(move |stream, mix: &mut Vec<f32>| {
				while let Some(mut buffer) = stream.dequeue_buffer() {
					let Some(data) = buffer.datas_mut().first_mut() else {
						continue;
					};
					mix.clear();
					mix.extend(samples(data));
					mixed(mix);
				}
			})
			.register()?;
		let format = format_pod(positions(channels));
		let mut parameters = [pw::spa::pod::Pod::from_bytes(&format).expect("a serialized pod")];
		stream.connect(
			pw::spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::DRIVER,
			&mut parameters,
		)?;
		Ok(Self {
			_listener: listener,
			stream,
			name,
			channels,
		})
	}

	/// Its node name.
	pub fn name(&self) -> &'static str {
		self.name
	}

	/// Run one graph cycle. Does nothing while no application is linked.
	pub fn cycle(&self) {
		let _ = self.stream.trigger_process();
	}

	/// Applications play into it now.
	pub fn plays(&self) -> bool {
		self.stream.state() == pw::stream::StreamState::Streaming
	}

	pub fn failure(&self) -> Option<String> {
		match self.stream.state() {
			pw::stream::StreamState::Error(error) => Some(error),
			_ => None,
		}
	}
}

impl Drop for Sink {
	fn drop(&mut self) {
		let _ = self.stream.disconnect();
	}
}
