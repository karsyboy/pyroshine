//! The session's sound on the PC's own speakers too, for a client that asks for it
//! (`localAudioPlayMode`).
//!
//! Applications play into the session's own sound server, never the PC's. A copy of what they
//! play goes to a stream on the user's sound server (PulseAudio, or PipeWire in its place), on its
//! default output. The two have different clocks: at most [`MAX_QUEUED`] waits, and silence is
//! played when nothing does. Nothing here ever holds the encoder up.
//!
//! Based on Moonshine's couch mirror.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pulseaudio::protocol as pulse;
use pulseaudio::{AsPlaybackSource as _, Client, ClientError, PlaybackStream};

use super::{AudioChannels, CAPTURE_SAMPLE_RATE};

/// The sound server of the user's desktop. The environment does not name it: this
/// process has a runtime directory of its own.
pub(super) fn desktop_server() -> PathBuf {
	crate::runtime::desktop_runtime_dir().join("pulse/native")
}

const COOKIE_BYTES: usize = 256;
/// The most sound that waits for the speakers.
const MAX_QUEUED: Duration = Duration::from_millis(150);
/// What the PC's sound server buffers.
const BUFFERED: Duration = Duration::from_millis(40);

/// Plays until dropped.
pub(super) struct Speakers {
	channels: AudioChannels,
	packets: crossbeam_channel::Sender<Vec<f32>>,
	recycled: crossbeam_channel::Receiver<Vec<f32>>,
}

#[derive(Debug, thiserror::Error)]
enum SpeakersError {
	#[error("the PC's sound server cannot be used: {0}")]
	Server(#[from] ClientError),
	#[error("the PC has no sound output")]
	NoOutput,
	#[error("cannot start its runtime: {0}")]
	Runtime(#[from] std::io::Error),
}

impl Speakers {
	/// `server` is the sound server's socket.
	pub(super) fn start(channels: AudioChannels, server: PathBuf) -> Self {
		let (packets, incoming) = crossbeam_channel::bounded(16);
		let (recycle, recycled) = crossbeam_channel::bounded(16);
		let spawned = std::thread::Builder::new().name("pc-speakers".into()).spawn(move || {
			if let Err(error) = play(channels, server, &incoming, &recycle) {
				tracing::warn!(%error, "The stream's sound does not play on the PC");
			}
		});
		if let Err(error) = spawned {
			tracing::warn!(%error, "The stream's sound does not play on the PC");
		}
		Self {
			channels,
			packets,
			recycled,
		}
	}

	pub(super) fn channels(&self) -> AudioChannels {
		self.channels
	}

	/// A packet the speakers have no room for is left out.
	pub(super) fn play(&self, samples: &[f32]) {
		let mut packet = self.recycled.try_recv().unwrap_or_default();
		packet.clear();
		packet.extend_from_slice(samples);
		let _ = self.packets.try_send(packet);
	}
}

fn samples(duration: Duration, channels: AudioChannels) -> usize {
	duration.as_millis() as usize * CAPTURE_SAMPLE_RATE as usize / 1000 * channels as usize
}

/// The speakers of the session's channels, in their order.
fn channel_map(channels: AudioChannels) -> pulse::ChannelMap {
	use pulse::ChannelPosition::*;
	const SPEAKERS: [pulse::ChannelPosition; 12] = [
		FrontLeft,
		FrontRight,
		FrontCenter,
		Lfe,
		RearLeft,
		RearRight,
		SideLeft,
		SideRight,
		TopFrontLeft,
		TopFrontRight,
		TopRearLeft,
		TopRearRight,
	];
	pulse::ChannelMap::new(SPEAKERS[..channels as usize].iter().copied())
}

/// Samples between the stream and the speakers.
#[derive(Default)]
struct Queue(Mutex<VecDeque<f32>>);

impl Queue {
	fn push(&self, packet: &[f32], channels: AudioChannels) {
		let mut queue = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		queue.extend(packet);
		// The speakers' clock is slower: the oldest sound goes, whole frames at a time.
		let excess = queue.len().saturating_sub(samples(MAX_QUEUED, channels));
		let channels = channels as usize;
		queue.drain(..excess.div_ceil(channels) * channels);
	}

	/// Fill what the sound server asks for, with silence where nothing waits.
	fn fill(&self, bytes: &mut [u8]) -> usize {
		let mut queue = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		let (samples, _) = bytes.as_chunks_mut::<4>();
		for sample in samples.iter_mut() {
			*sample = queue.pop_front().unwrap_or(0.0).to_le_bytes();
		}
		samples.len() * 4
	}
}

fn play(
	channels: AudioChannels,
	server: PathBuf,
	packets: &crossbeam_channel::Receiver<Vec<f32>>,
	recycle: &crossbeam_channel::Sender<Vec<f32>>,
) -> Result<(), SpeakersError> {
	let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
	let queue = Arc::new(Queue::default());
	let (_client, stream) = runtime.block_on(open(channels, server, queue.clone()))?;
	// Ends when the encoder drops its side.
	for packet in packets {
		queue.push(&packet, channels);
		let _ = recycle.try_send(packet);
	}
	let _ = runtime.block_on(stream.delete());
	tracing::debug!("The stream's sound no longer plays on the PC");
	Ok(())
}

async fn open(
	channels: AudioChannels,
	server: PathBuf,
	queue: Arc<Queue>,
) -> Result<(Client, PlaybackStream), SpeakersError> {
	let socket = std::os::unix::net::UnixStream::connect(server).map_err(ClientError::from)?;
	// PulseAudio lets the same user in without a cookie, or with a wrong one.
	// PipeWire ignores what it says, but refuses one of another length.
	let cookie = pulseaudio::cookie_path_from_env()
		.and_then(|path| std::fs::read(path).ok())
		.filter(|cookie| cookie.len() == COOKIE_BYTES)
		.unwrap_or_else(|| vec![0; COOKIE_BYTES]);
	let client = Client::new_unix(c"Pyroshine", socket, Some(cookie))?;
	let output = client
		.server_info()
		.await?
		.default_sink_name
		.ok_or(SpeakersError::NoOutput)?;
	let buffered = (samples(BUFFERED, channels) * 4) as u32;
	let mut params = pulse::PlaybackStreamParams {
		sample_spec: pulse::SampleSpec {
			format: pulse::SampleFormat::Float32Le,
			channels: channels as u8,
			sample_rate: CAPTURE_SAMPLE_RATE,
		},
		channel_map: channel_map(channels),
		cvolume: Some(pulse::ChannelVolume::norm(channels as u8)),
		sink_name: Some(output.clone()),
		buffer_attr: pulse::stream::BufferAttr {
			max_length: u32::MAX,
			target_length: buffered,
			pre_buffering: buffered,
			minimum_request_length: u32::MAX,
			fragment_size: u32::MAX,
		},
		flags: pulse::stream::StreamFlags {
			adjust_latency: true,
			..Default::default()
		},
		..Default::default()
	};
	// What a volume mixer shows.
	params.props.set(pulse::Prop::MediaName, c"Streamed game");
	let source = move |bytes: &mut [u8]| queue.fill(bytes);
	let stream = client
		.create_playback_stream(params, source.as_playback_source())
		.await?;
	tracing::info!(output = %output.to_string_lossy(), "The stream's sound also plays on the PC");
	Ok((client, stream))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_queue_keeps_whole_frames_of_the_newest_sound() {
		let queue = Queue::default();
		let limit = samples(MAX_QUEUED, AudioChannels::Stereo);
		// Left is positive and right negative throughout.
		let packet: Vec<f32> = (0..limit + 7 * 2)
			.map(|n| if n % 2 == 0 { n as f32 } else { -(n as f32) })
			.collect();
		queue.push(&packet, AudioChannels::Stereo);
		let mut bytes = vec![0; (limit + 4) * 4];
		assert_eq!(queue.fill(&mut bytes), bytes.len());
		let played: Vec<f32> = bytes
			.as_chunks::<4>()
			.0
			.iter()
			.map(|b| f32::from_le_bytes(*b))
			.collect();
		assert_eq!(played[..2], [14.0, -15.0], "the oldest frames went");
		assert_eq!(played[limit..], [0.0; 4], "then silence");
	}
}
