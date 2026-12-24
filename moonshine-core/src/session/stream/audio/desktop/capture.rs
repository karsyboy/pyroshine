//! The recording of the desktop's sink.

use std::cell::RefCell;
use std::rc::Rc;

use pipewire as pw;

use super::packet_buffer::PacketBuffer;
use crate::session::stream::audio::pipewire::{format_pod, positions, samples};
use crate::session::stream::audio::{AudioChannels, CAPTURE_SAMPLE_RATE};

/// The recorded sound, shared with the PipeWire callbacks.
pub(super) struct Capture {
	pub buffer: Rc<RefCell<PacketBuffer>>,
	_listener: pw::stream::StreamListener<()>,
	stream: pw::stream::StreamRc,
}

impl Capture {
	/// Record the sink `target`, or the default one.
	pub fn new(
		core: pw::core::CoreRc,
		channels: AudioChannels,
		packet_frames: usize,
		target: Option<&str>,
	) -> Result<Self, pw::Error> {
		let stream = pw::stream::StreamRc::new(
			core,
			"pyroshine-desktop-audio",
			pw::properties::properties! {
				*pw::keys::MEDIA_TYPE => "Audio",
				*pw::keys::MEDIA_CATEGORY => "Capture",
				*pw::keys::MEDIA_ROLE => "Music",
				*pw::keys::STREAM_CAPTURE_SINK => "true",
				*pw::keys::NODE_LATENCY => format!("{packet_frames}/{CAPTURE_SAMPLE_RATE}"),
				*pw::keys::APP_NAME => "Pyroshine",
				"target.object" => target.unwrap_or("@DEFAULT_AUDIO_SINK@"),
				"node.description" => "Pyroshine Desktop Mode",
			},
		)?;
		let buffer = Rc::new(RefCell::new(PacketBuffer::new(channels, packet_frames)));
		let recorded = buffer.clone();
		let listener = stream
			.add_local_listener::<()>()
			.state_changed(|_, _, old, new| tracing::debug!(?old, ?new, "Desktop audio stream state"))
			.process(move |stream, _| {
				if let Some(mut buffer) = stream.dequeue_buffer()
					&& let Some(data) = buffer.datas_mut().first_mut()
				{
					recorded.borrow_mut().push(samples(data));
				}
			})
			.register()?;
		let format = format_pod(positions(channels));
		let mut parameters = [pw::spa::pod::Pod::from_bytes(&format).expect("a serialized pod")];
		stream.connect(
			pw::spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut parameters,
		)?;
		Ok(Self {
			buffer,
			_listener: listener,
			stream,
		})
	}

	/// The stream ended with an error, so no samples arrive any more.
	pub fn failed(&self) -> bool {
		matches!(self.stream.state(), pw::stream::StreamState::Error(_))
	}
}

impl Drop for Capture {
	fn drop(&mut self) {
		let _ = self.stream.disconnect();
	}
}
