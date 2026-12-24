//! The client's microphone as a PipeWire source.

use pipewire as pw;

use super::format::{MONO, format_pod};
use crate::session::stream::audio::microphone::{MICROPHONE_SAMPLE_RATE, MicrophoneFeed};

/// Frames written when PipeWire does not say how many it wants (10 ms).
const FALLBACK_FRAMES: usize = (MICROPHONE_SAMPLE_RATE / 100) as usize;

/// How applications see a microphone.
pub(in crate::session::stream::audio) struct MicrophoneIdentity {
	pub node_name: &'static str,
	/// WirePlumber makes the source with the highest priority the default one.
	/// `None` leaves the desktop's own choice alone.
	pub priority: Option<u32>,
}

pub(in crate::session::stream::audio) struct MicrophoneSource {
	_listener: pw::stream::StreamListener<Vec<f32>>,
	stream: pw::stream::StreamRc,
}

impl MicrophoneSource {
	/// It takes `feed`'s samples while an application records.
	pub fn new(core: pw::core::CoreRc, identity: MicrophoneIdentity, feed: MicrophoneFeed) -> Result<Self, pw::Error> {
		let mut properties = pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Playback",
			*pw::keys::MEDIA_CLASS => "Audio/Source",
			*pw::keys::MEDIA_ROLE => "Communication",
			*pw::keys::NODE_NAME => identity.node_name,
			*pw::keys::NODE_DESCRIPTION => "Pyroshine client microphone",
			*pw::keys::NODE_LATENCY => format!("{FALLBACK_FRAMES}/{MICROPHONE_SAMPLE_RATE}"),
			*pw::keys::AUDIO_CHANNELS => "1",
			"audio.position" => "MONO",
		};
		if let Some(priority) = identity.priority {
			properties.insert("priority.session", priority.to_string());
		}
		let stream = pw::stream::StreamRc::new(core, identity.node_name, properties)?;
		let listener = stream
			.add_local_listener_with_user_data(Vec::new())
			.state_changed(|_, _, old, new| tracing::debug!(?old, ?new, "Microphone source state"))
			.process(move |stream, samples: &mut Vec<f32>| {
				let Some(mut buffer) = stream.dequeue_buffer() else {
					return;
				};
				let requested = usize::try_from(buffer.requested()).unwrap_or(0);
				let Some(data) = buffer.datas_mut().first_mut() else {
					return;
				};
				let Some(bytes) = data.data() else {
					return;
				};
				let capacity = bytes.len() / 4;
				let frames = match requested {
					0 => FALLBACK_FRAMES,
					requested => requested,
				}
				.min(capacity);
				samples.resize(frames, 0.0);
				feed.pull(samples);
				for (out, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples.iter()) {
					*out = sample.to_le_bytes();
				}
				let chunk = data.chunk_mut();
				*chunk.offset_mut() = 0;
				*chunk.stride_mut() = 4;
				*chunk.size_mut() = (frames * 4) as u32;
			})
			.register()?;
		let format = format_pod(MONO);
		let mut parameters = [pw::spa::pod::Pod::from_bytes(&format).expect("a serialized pod")];
		stream.connect(
			pw::spa::utils::Direction::Output,
			None,
			pw::stream::StreamFlags::MAP_BUFFERS,
			&mut parameters,
		)?;
		Ok(Self {
			_listener: listener,
			stream,
		})
	}

	/// An application records from it now.
	pub fn records(&self) -> bool {
		self.stream.state() == pw::stream::StreamState::Streaming
	}
}

impl Drop for MicrophoneSource {
	fn drop(&mut self) {
		let _ = self.stream.disconnect();
	}
}
