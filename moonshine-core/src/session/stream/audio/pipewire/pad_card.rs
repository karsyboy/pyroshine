//! The sound card of a virtual DualSense in the session's PipeWire.
//!
//! A real one is a USB sound card with four channels: the first two are its
//! speaker or headset, the other two the actuators. Games and Proton look for it
//! by the name that PipeWire gives it, so the virtual one has the same. It never
//! becomes the session's default output or microphone. Based on Moonshine's.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use pipewire as pw;
use pw::spa::sys::*;
use rustix::event::EventfdFlags;

use super::connection::Connection;
use super::format::{format_pod, samples};
use crate::session::stream::audio::CAPTURE_SAMPLE_RATE;
use crate::session::stream::audio::interval_timer::IntervalTimer;
use crate::session::stream::control::input::pad_sound::{HAPTICS_BLOCK, MICROPHONE_BLOCK, PadSound, Stream};

/// The card's own clock, as a real card has: one graph cycle, and so one block
/// for the actuators, each millisecond.
const CYCLE: Duration = Duration::from_micros(HAPTICS_BLOCK as u64 * 1_000_000 / CAPTURE_SAMPLE_RATE as u64);

/// The pad a card belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardModel {
	pub edge: bool,
	/// The pad's number in the session.
	pub number: u8,
}

impl CardModel {
	fn description(self) -> &'static str {
		if self.edge {
			"DualSense Edge Wireless Controller"
		} else {
			"DualSense Wireless Controller"
		}
	}

	/// As ALSA's udev rules and PipeWire name a real one.
	fn node_name(self, direction: &str, profile: &str) -> String {
		let product = self.description().replace(' ', "_");
		let number = self.number;
		format!("{direction}.usb-Sony_Interactive_Entertainment_{product}-0{number}.{profile}")
	}
}

/// A pad's sound card. It goes when this is dropped.
pub(crate) struct PadCard {
	quit: Arc<OwnedFd>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl PadCard {
	/// Plug the card of `model` into the PipeWire at `socket`.
	pub fn new(socket: &Path, model: CardModel, sound: Arc<PadSound>) -> std::io::Result<Self> {
		let quit = Arc::new(rustix::event::eventfd(0, EventfdFlags::CLOEXEC)?);
		let socket = socket.to_string_lossy().into_owned();
		let thread = std::thread::Builder::new().name("pad-card".into()).spawn({
			let quit = quit.clone();
			move || {
				if let Err(error) = run(socket, model, &sound, &quit) {
					tracing::warn!(?model, %error, "A controller has no sound card");
				}
			}
		})?;
		Ok(Self {
			quit,
			thread: Some(thread),
		})
	}

	/// It lost the PipeWire, or never reached it.
	pub fn ended(&self) -> bool {
		self.thread.as_ref().is_none_or(std::thread::JoinHandle::is_finished)
	}
}

impl Drop for PadCard {
	fn drop(&mut self) {
		let _ = rustix::io::write(&self.quit, &1u64.to_ne_bytes());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

fn run(socket: String, model: CardModel, sound: &Arc<PadSound>, quit: &OwnedFd) -> Result<(), super::AudioServerError> {
	use super::AudioServerError::Clock;
	let connection = Connection::connect(Some(socket))?;
	let speaker = Node::speaker(&connection, model, sound.clone())?;
	let _microphone = sound
		.has_microphone()
		.then(|| Node::microphone(&connection, model, sound.clone()))
		.transpose()?;
	let mut clock = IntervalTimer::new().map_err(Clock)?;
	let mut ticking = false;
	tracing::debug!(?model, "A controller has a sound card");
	// The session's PipeWire ends before the session's pads do.
	while connection.failure().is_none() {
		// It ticks only while a game plays on the pad.
		if speaker.runs() != ticking {
			ticking = !ticking;
			clock
				.set_interval(if ticking { CYCLE } else { Duration::ZERO })
				.map_err(Clock)?;
		}
		let readable = |fd| libc::pollfd {
			fd,
			events: libc::POLLIN,
			revents: 0,
		};
		let mut fds = [
			readable(connection.fd()),
			readable(clock.as_raw_fd()),
			readable(quit.as_raw_fd()),
		];
		// SAFETY: a valid pollfd array for the call.
		unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
		if fds[2].revents != 0 {
			break;
		}
		if fds[0].revents != 0 {
			connection.dispatch();
		}
		if fds[1].revents != 0 && clock.read().map_err(Clock)? > 0 {
			let _ = speaker.stream.trigger_process();
		}
	}
	Ok(())
}

/// One of the card's two nodes, with the scratch memory of its callback.
struct Node<T> {
	_listener: pw::stream::StreamListener<T>,
	stream: pw::stream::StreamRc,
}

impl<T> Drop for Node<T> {
	fn drop(&mut self) {
		let _ = self.stream.disconnect();
	}
}

/// What both nodes say about the device.
fn properties(model: CardModel, class: &str, name: String, positions: &str) -> pw::properties::PropertiesBox {
	pw::properties::properties! {
		*pw::keys::MEDIA_TYPE => "Audio",
		*pw::keys::MEDIA_CLASS => class,
		*pw::keys::NODE_NAME => name,
		*pw::keys::NODE_DESCRIPTION => model.description(),
		*pw::keys::AUDIO_CHANNELS => positions.split(',').count().to_string(),
		"audio.position" => positions,
		// Below the session's own output and microphone.
		"priority.session" => "1",
		"device.class" => "sound",
		"device.bus" => "usb",
		"device.vendor.id" => "0x054c",
		"device.product.id" => if model.edge { "0x0df2" } else { "0x0ce6" },
		"device.product.name" => model.description(),
		"alsa.card_name" => model.description(),
	}
}

/// What a game played, taken apart.
#[derive(Default)]
struct Played {
	samples: Vec<i16>,
	speaker: Vec<[i16; 2]>,
	haptics: Vec<[i16; 2]>,
}

impl Node<Played> {
	fn speaker(connection: &Connection, model: CardModel, sound: Arc<PadSound>) -> Result<Self, pw::Error> {
		let name = model.node_name("alsa_output", "analog-surround-40");
		let mut properties = properties(model, "Audio/Sink", name, "FL,FR,RL,RR");
		// The actuators' sound must not wait for the session's longer cycles, so the
		// card drives a graph of its own (see `run`).
		for (key, value) in [
			(
				*pw::keys::NODE_LATENCY,
				format!("{HAPTICS_BLOCK}/{CAPTURE_SAMPLE_RATE}"),
			),
			("node.force-quantum", HAPTICS_BLOCK.to_string()),
			("node.force-rate", CAPTURE_SAMPLE_RATE.to_string()),
			// Below the session's outputs: it drives only what plays to it.
			("priority.driver", "1000".to_owned()),
		] {
			properties.insert(key, value);
		}
		let stream = pw::stream::StreamRc::new(connection.core.clone(), model.description(), properties)?;
		let listener = stream
			.add_local_listener_with_user_data(Played::default())
			.process(move |stream, played| {
				let Some(mut buffer) = stream.dequeue_buffer() else {
					return;
				};
				let Some(data) = buffer.datas_mut().first_mut() else {
					return;
				};
				played.samples.clear();
				played
					.samples
					.extend(samples(data).map(|sample| (sample * 32768.0).round() as i16));
				played.speaker.clear();
				played.haptics.clear();
				for [left, right, left_actuator, right_actuator] in played.samples.as_chunks::<4>().0 {
					played.speaker.push([*left, *right]);
					played.haptics.push([*left_actuator, *right_actuator]);
				}
				sound.play(Stream::Speaker, &played.speaker);
				sound.play(Stream::Haptics, &played.haptics);
			})
			.register()?;
		let positions = [
			SPA_AUDIO_CHANNEL_FL,
			SPA_AUDIO_CHANNEL_FR,
			SPA_AUDIO_CHANNEL_RL,
			SPA_AUDIO_CHANNEL_RR,
		];
		connect(
			&stream,
			pw::spa::utils::Direction::Input,
			pw::stream::StreamFlags::DRIVER,
			&positions,
		)?;
		Ok(Self {
			_listener: listener,
			stream,
		})
	}

	/// A game plays to it now.
	fn runs(&self) -> bool {
		self.stream.state() == pw::stream::StreamState::Streaming
	}
}

impl Node<Vec<f32>> {
	fn microphone(connection: &Connection, model: CardModel, sound: Arc<PadSound>) -> Result<Self, pw::Error> {
		const CHANNELS: usize = 2;
		let name = model.node_name("alsa_input", "analog-stereo");
		let mut properties = properties(model, "Audio/Source", name, "FL,FR");
		properties.insert(
			*pw::keys::NODE_LATENCY,
			format!("{MICROPHONE_BLOCK}/{CAPTURE_SAMPLE_RATE}"),
		);
		let stream = pw::stream::StreamRc::new(connection.core.clone(), model.description(), properties)?;
		let listener = stream
			.add_local_listener_with_user_data(Vec::new())
			.process(move |stream, samples: &mut Vec<f32>| {
				let Some(mut buffer) = stream.dequeue_buffer() else {
					return;
				};
				let requested = usize::try_from(buffer.requested()).unwrap_or(0);
				let Some(data) = buffer.datas_mut().first_mut() else {
					return;
				};
				let Some(bytes) = data.data() else { return };
				let frames = match requested {
					0 => MICROPHONE_BLOCK,
					requested => requested,
				}
				.min(bytes.len() / (CHANNELS * 4));
				samples.resize(frames * CHANNELS, 0.0);
				sound.read_microphone(samples);
				for (out, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples.iter()) {
					*out = sample.to_le_bytes();
				}
				let chunk = data.chunk_mut();
				*chunk.offset_mut() = 0;
				*chunk.stride_mut() = (CHANNELS * 4) as i32;
				*chunk.size_mut() = (frames * CHANNELS * 4) as u32;
			})
			.register()?;
		connect(
			&stream,
			pw::spa::utils::Direction::Output,
			pw::stream::StreamFlags::empty(),
			&[SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR],
		)?;
		Ok(Self {
			_listener: listener,
			stream,
		})
	}
}

fn connect(
	stream: &pw::stream::StreamRc,
	direction: pw::spa::utils::Direction,
	flags: pw::stream::StreamFlags,
	positions: &[u32],
) -> Result<(), pw::Error> {
	let format = format_pod(positions);
	let mut parameters = [pw::spa::pod::Pod::from_bytes(&format).expect("a serialized pod")];
	stream.connect(
		direction,
		None,
		flags | pw::stream::StreamFlags::MAP_BUFFERS,
		&mut parameters,
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Games compare these names.
	#[test]
	fn cards_have_the_names_of_real_ones() {
		let plain = CardModel { edge: false, number: 0 };
		assert_eq!(
			plain.node_name("alsa_output", "analog-surround-40"),
			"alsa_output.usb-Sony_Interactive_Entertainment_DualSense_Wireless_Controller-00.analog-surround-40"
		);
		let edge = CardModel { edge: true, number: 1 };
		assert_eq!(
			edge.node_name("alsa_input", "analog-stereo"),
			"alsa_input.usb-Sony_Interactive_Entertainment_DualSense_Edge_Wireless_Controller-01.analog-stereo"
		);
	}
}
