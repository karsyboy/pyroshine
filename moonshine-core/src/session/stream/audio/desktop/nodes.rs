//! The PipeWire streams of Desktop Mode: the recorded sink and the client's microphone.

use std::cell::RefCell;
use std::os::fd::{AsRawFd, RawFd};
use std::rc::Rc;

use pipewire as pw;
use pw::spa::pod::{Object, Pod, Property, Value, ValueArray};
use pw::spa::sys as spa_sys;
use pw::spa::utils::Id;

use super::packet_buffer::PacketBuffer;
use crate::session::stream::audio::microphone::{MICROPHONE_SAMPLE_RATE, MicrophoneFeed};
use crate::session::stream::audio::pulse_server::CAPTURE_SAMPLE_RATE;

/// PipeWire channel positions in the order the Opus layouts expect
/// (`buffer::output_positions`).
fn positions(channels: u8) -> &'static [u32] {
	match channels {
		6 => &[
			spa_sys::SPA_AUDIO_CHANNEL_FL,
			spa_sys::SPA_AUDIO_CHANNEL_FR,
			spa_sys::SPA_AUDIO_CHANNEL_FC,
			spa_sys::SPA_AUDIO_CHANNEL_LFE,
			spa_sys::SPA_AUDIO_CHANNEL_RL,
			spa_sys::SPA_AUDIO_CHANNEL_RR,
		],
		8 => &[
			spa_sys::SPA_AUDIO_CHANNEL_FL,
			spa_sys::SPA_AUDIO_CHANNEL_FR,
			spa_sys::SPA_AUDIO_CHANNEL_FC,
			spa_sys::SPA_AUDIO_CHANNEL_LFE,
			spa_sys::SPA_AUDIO_CHANNEL_RL,
			spa_sys::SPA_AUDIO_CHANNEL_RR,
			spa_sys::SPA_AUDIO_CHANNEL_SL,
			spa_sys::SPA_AUDIO_CHANNEL_SR,
		],
		12 => &[
			spa_sys::SPA_AUDIO_CHANNEL_FL,
			spa_sys::SPA_AUDIO_CHANNEL_FR,
			spa_sys::SPA_AUDIO_CHANNEL_FC,
			spa_sys::SPA_AUDIO_CHANNEL_LFE,
			spa_sys::SPA_AUDIO_CHANNEL_RL,
			spa_sys::SPA_AUDIO_CHANNEL_RR,
			spa_sys::SPA_AUDIO_CHANNEL_SL,
			spa_sys::SPA_AUDIO_CHANNEL_SR,
			spa_sys::SPA_AUDIO_CHANNEL_TFL,
			spa_sys::SPA_AUDIO_CHANNEL_TFR,
			spa_sys::SPA_AUDIO_CHANNEL_TRL,
			spa_sys::SPA_AUDIO_CHANNEL_TRR,
		],
		1 => &[spa_sys::SPA_AUDIO_CHANNEL_MONO],
		_ => &[spa_sys::SPA_AUDIO_CHANNEL_FL, spa_sys::SPA_AUDIO_CHANNEL_FR],
	}
}

fn format_pod(channels: u8) -> Vec<u8> {
	let value = Value::Object(Object {
		type_: spa_sys::SPA_TYPE_OBJECT_Format,
		id: spa_sys::SPA_PARAM_EnumFormat,
		properties: vec![
			Property::new(
				spa_sys::SPA_FORMAT_mediaType,
				Value::Id(Id(spa_sys::SPA_MEDIA_TYPE_audio)),
			),
			Property::new(
				spa_sys::SPA_FORMAT_mediaSubtype,
				Value::Id(Id(spa_sys::SPA_MEDIA_SUBTYPE_raw)),
			),
			Property::new(
				spa_sys::SPA_FORMAT_AUDIO_format,
				Value::Id(Id(spa_sys::SPA_AUDIO_FORMAT_F32_LE)),
			),
			Property::new(spa_sys::SPA_FORMAT_AUDIO_rate, Value::Int(CAPTURE_SAMPLE_RATE as i32)),
			Property::new(spa_sys::SPA_FORMAT_AUDIO_channels, Value::Int(i32::from(channels))),
			Property::new(
				spa_sys::SPA_FORMAT_AUDIO_position,
				Value::ValueArray(ValueArray::Id(positions(channels).iter().map(|&p| Id(p)).collect())),
			),
		],
	});
	pw::spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
		.expect("serializing a well-formed pod")
		.0
		.into_inner()
}

/// A connection to the desktop's PipeWire.
pub(super) struct PipeWire {
	mainloop: pw::main_loop::MainLoopRc,
	_context: pw::context::ContextRc,
	core: pw::core::CoreRc,
}

impl PipeWire {
	pub fn connect() -> Result<Self, String> {
		pw::init();
		let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
		let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
		let remote = crate::runtime::desktop_pipewire_remote()
			.map(|remote| pw::properties::properties! { "remote.name" => remote });
		let core = context
			.connect_rc(remote)
			.map_err(|e| format!("cannot reach the desktop's PipeWire: {e}"))?;
		Ok(Self {
			mainloop,
			_context: context,
			core,
		})
	}

	/// Readable when [`Self::dispatch`] has something to do.
	pub fn fd(&self) -> RawFd {
		self.mainloop.loop_().fd().as_raw_fd()
	}

	/// Run the stream callbacks that are due.
	pub fn dispatch(&self) {
		self.mainloop.loop_().iterate(pw::loop_::Timeout::None);
	}
}

/// Capture state shared with the PipeWire callbacks.
pub(super) struct Capture {
	pub buffer: Rc<RefCell<PacketBuffer>>,
	_listener: pw::stream::StreamListener<()>,
	stream: pw::stream::StreamRc,
}

impl Capture {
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

/// Record the sink `target`, or the default one.
pub(super) fn connect(
	pipewire: &PipeWire,
	channels: u8,
	packet_frames: usize,
	target: Option<&str>,
) -> Result<Capture, String> {
	let latency = format!("{packet_frames}/{CAPTURE_SAMPLE_RATE}");
	let stream = pw::stream::StreamRc::new(
		pipewire.core.clone(),
		"pyroshine-desktop-audio",
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => "Music",
			*pw::keys::STREAM_CAPTURE_SINK => "true",
			*pw::keys::NODE_LATENCY => latency.as_str(),
			*pw::keys::APP_NAME => "Pyroshine",
			"target.object" => target.unwrap_or("@DEFAULT_AUDIO_SINK@"),
			"node.description" => "Pyroshine Desktop Mode",
		},
	)
	.map_err(|e| format!("cannot create the PipeWire audio stream: {e}"))?;
	let buffer = Rc::new(RefCell::new(PacketBuffer::new(channels, packet_frames)));
	let process_buffer = buffer.clone();
	let listener = stream
		.add_local_listener::<()>()
		.state_changed(|_, _, old, new| tracing::debug!(?old, ?new, "Desktop audio stream state"))
		.process(move |stream, _| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let datas = buffer.datas_mut();
			let Some(data) = datas.first_mut() else {
				return;
			};
			let chunk = data.chunk();
			let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
			if let Some(bytes) = data.data() {
				let end = (offset + size).min(bytes.len());
				let bytes = &bytes[offset.min(end)..end];
				// F32LE interleaved, as negotiated.
				let samples: Vec<f32> = bytes
					.as_chunks::<4>()
					.0
					.iter()
					.map(|b| f32::from_le_bytes(*b))
					.collect();
				process_buffer.borrow_mut().push(&samples);
			}
		})
		.register()
		.map_err(|e| format!("cannot listen to the PipeWire audio stream: {e}"))?;
	let pod = format_pod(channels);
	let mut params = [Pod::from_bytes(&pod).expect("serialized pod")];
	stream
		.connect(
			pw::spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut params,
		)
		.map_err(|e| format!("cannot connect the desktop audio capture: {e}"))?;
	Ok(Capture {
		buffer,
		_listener: listener,
		stream,
	})
}

/// The client's microphone as a PipeWire source node.
pub(super) struct MicrophoneSource {
	_listener: pw::stream::StreamListener<()>,
	stream: pw::stream::StreamRc,
}

impl Drop for MicrophoneSource {
	fn drop(&mut self) {
		let _ = self.stream.disconnect();
	}
}

/// Frames written when PipeWire does not say how many it wants (10 ms).
const MICROPHONE_FALLBACK_FRAMES: usize = (MICROPHONE_SAMPLE_RATE / 100) as usize;

pub(super) fn connect_microphone(pipewire: &PipeWire, feed: MicrophoneFeed) -> Result<MicrophoneSource, String> {
	let latency = format!("{MICROPHONE_FALLBACK_FRAMES}/{MICROPHONE_SAMPLE_RATE}");
	let stream = pw::stream::StreamRc::new(
		pipewire.core.clone(),
		"pyroshine-microphone",
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CLASS => "Audio/Source",
			*pw::keys::MEDIA_ROLE => "Communication",
			*pw::keys::NODE_NAME => "pyroshine.microphone",
			*pw::keys::NODE_DESCRIPTION => "Pyroshine client microphone",
			*pw::keys::NODE_LATENCY => latency.as_str(),
			*pw::keys::APP_NAME => "Pyroshine",
		},
	)
	.map_err(|e| format!("cannot create the PipeWire microphone: {e}"))?;
	let mut samples: Vec<f32> = Vec::new();
	let listener = stream
		.add_local_listener::<()>()
		.state_changed(|_, _, old, new| tracing::debug!(?old, ?new, "Microphone source state"))
		.process(move |stream, _| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let requested = usize::try_from(buffer.requested()).unwrap_or(0);
			let datas = buffer.datas_mut();
			let Some(data) = datas.first_mut() else {
				return;
			};
			let Some(bytes) = data.data() else {
				return;
			};
			let capacity = bytes.len() / 4;
			let frames = match requested {
				0 => MICROPHONE_FALLBACK_FRAMES,
				requested => requested,
			}
			.min(capacity);
			samples.resize(frames, 0.0);
			feed.pull(&mut samples);
			for (out, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&samples) {
				*out = sample.to_le_bytes();
			}
			let chunk = data.chunk_mut();
			*chunk.offset_mut() = 0;
			*chunk.stride_mut() = 4;
			*chunk.size_mut() = (frames * 4) as u32;
		})
		.register()
		.map_err(|e| format!("cannot listen to the PipeWire microphone: {e}"))?;
	let pod = format_pod(1);
	let mut params = [Pod::from_bytes(&pod).expect("serialized pod")];
	stream
		.connect(
			pw::spa::utils::Direction::Output,
			None,
			pw::stream::StreamFlags::MAP_BUFFERS,
			&mut params,
		)
		.map_err(|e| format!("cannot connect the PipeWire microphone: {e}"))?;
	Ok(MicrophoneSource {
		_listener: listener,
		stream,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn layouts_match_the_opus_channel_order() {
		assert_eq!(positions(1), &[spa_sys::SPA_AUDIO_CHANNEL_MONO]);
		assert_eq!(positions(2).len(), 2);
		assert_eq!(positions(6)[3], spa_sys::SPA_AUDIO_CHANNEL_LFE);
		assert_eq!(positions(8)[7], spa_sys::SPA_AUDIO_CHANNEL_SR);
		assert_eq!(positions(12)[..8], *positions(8));
		assert_eq!(positions(12)[11], spa_sys::SPA_AUDIO_CHANNEL_TRR);
	}
}
