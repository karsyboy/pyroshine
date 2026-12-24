//! What a client's stream does with the sound for its listener: night mode ([`super::night`]) and
//! headphone surround ([`super::headphones`]).
//!
//! Both can be switched during a stream. Headphone surround also needs the application's sound in
//! 7.1, which it is asked for only where a stereo stream starts with it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::headphones::{Binaural, downmix};
use super::night::NightMode;
use super::{AudioChannels, AudioStreamContext};

/// How a stream starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Listening {
	pub night_mode: bool,
	pub headphone_surround: bool,
}

impl Listening {
	/// The channels the application plays in for a stream with `channels`.
	pub(crate) fn capture_channels(self, channels: AudioChannels) -> AudioChannels {
		match channels {
			AudioChannels::Stereo if self.headphone_surround => AudioChannels::Surround71,
			channels => channels,
		}
	}
}

/// A client's own choice; `None` leaves it to the next in line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListeningChoice {
	pub night_mode: Option<bool>,
	pub headphone_surround: Option<bool>,
}

impl ListeningChoice {
	pub(crate) fn or(self, other: Self) -> Self {
		Self {
			night_mode: self.night_mode.or(other.night_mode),
			headphone_surround: self.headphone_surround.or(other.headphone_surround),
		}
	}

	pub(crate) fn unwrap_or(self, host: Listening) -> Listening {
		Listening {
			night_mode: self.night_mode.unwrap_or(host.night_mode),
			headphone_surround: self.headphone_surround.unwrap_or(host.headphone_surround),
		}
	}
}

/// The switches of the running stream.
#[derive(Debug)]
pub(crate) struct ListeningSwitches {
	pub(crate) night_mode: AtomicBool,
	pub(crate) headphone_surround: AtomicBool,
	stream_channels: AtomicU8,
	capture_channels: AtomicU8,
}

impl ListeningSwitches {
	pub(crate) fn new(context: &AudioStreamContext) -> Self {
		let switches = Self {
			night_mode: AtomicBool::new(false),
			headphone_surround: AtomicBool::new(false),
			stream_channels: AtomicU8::new(0),
			capture_channels: AtomicU8::new(0),
		};
		switches.start(context);
		switches
	}

	/// The next client starts with its own.
	pub(super) fn start(&self, context: &AudioStreamContext) {
		let store = |switch: &AtomicBool, on| switch.store(on, Ordering::Relaxed);
		store(&self.night_mode, context.listening.night_mode);
		store(&self.headphone_surround, context.listening.headphone_surround);
		self.stream_channels
			.store(context.audio_config.channels as u8, Ordering::Relaxed);
		self.capture_channels
			.store(context.capture_channels() as u8, Ordering::Relaxed);
	}

	/// The client asked for surround and places it itself.
	pub(crate) fn surround_stream(&self) -> bool {
		self.stream_channels.load(Ordering::Relaxed) != AudioChannels::Stereo as u8
	}

	/// The application plays in more channels than the stream has.
	pub(crate) fn surround_capture(&self) -> bool {
		self.capture_channels.load(Ordering::Relaxed) > self.stream_channels.load(Ordering::Relaxed)
	}
}

/// Applies the switches to one stream's sound.
pub(super) struct Listener {
	switches: Arc<ListeningSwitches>,
	stream_channels: usize,
	/// 7.1 capture of a stereo stream.
	folds_down: bool,
	night_mode: NightMode,
	binaural: Binaural,
	stereo: Vec<f32>,
}

impl Listener {
	pub(super) fn new(switches: Arc<ListeningSwitches>, context: &AudioStreamContext) -> Self {
		Self {
			switches,
			stream_channels: context.audio_config.channels as usize,
			folds_down: context.capture_channels() != context.audio_config.channels,
			night_mode: NightMode::default(),
			binaural: Binaural::default(),
			stereo: Vec::new(),
		}
	}

	/// The captured samples as the client gets them.
	pub(super) fn process<'a>(&'a mut self, captured: &'a mut [f32]) -> &'a [f32] {
		let samples = if self.folds_down {
			if self.switches.headphone_surround.load(Ordering::Relaxed) {
				self.binaural.render(captured, &mut self.stereo);
			} else {
				downmix(captured, &mut self.stereo);
			}
			&mut self.stereo[..]
		} else {
			captured
		};
		if self.switches.night_mode.load(Ordering::Relaxed) {
			self.night_mode.process(samples, self.stream_channels);
		} else {
			self.night_mode = NightMode::default();
		}
		samples
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::audio::AudioConfig;

	fn context(channels: AudioChannels, listening: Listening) -> AudioStreamContext {
		AudioStreamContext {
			packet_duration_ms: 5,
			audio_config: AudioConfig::from_channels(channels, 0, false),
			listening,
			..Default::default()
		}
	}

	#[test]
	fn a_choice_goes_before_the_hosts() {
		let host = Listening {
			night_mode: true,
			headphone_surround: false,
		};
		let choice = |night_mode, headphone_surround| ListeningChoice {
			night_mode,
			headphone_surround,
		};
		let resolved = choice(None, Some(true))
			.or(choice(Some(false), Some(false)))
			.unwrap_or(host);
		assert_eq!(
			resolved,
			Listening {
				night_mode: false,
				headphone_surround: true
			}
		);
		assert_eq!(ListeningChoice::default().unwrap_or(host), host);
	}

	#[test]
	fn only_a_stereo_stream_with_headphone_surround_captures_more_than_it_sends() {
		let on = Listening {
			headphone_surround: true,
			..Default::default()
		};
		for (channels, listening, captured) in [
			(AudioChannels::Stereo, Listening::default(), AudioChannels::Stereo),
			(AudioChannels::Stereo, on, AudioChannels::Surround71),
			(AudioChannels::Surround51, on, AudioChannels::Surround51),
		] {
			assert_eq!(context(channels, listening).capture_channels(), captured);
		}
	}

	#[test]
	fn an_untouched_stream_keeps_its_samples() {
		let context = context(AudioChannels::Stereo, Listening::default());
		let switches = Arc::new(ListeningSwitches::new(&context));
		let mut listener = Listener::new(switches.clone(), &context);
		let mut samples: Vec<f32> = (0..480).map(|n| (n as f32 / 40.0).sin() / 2.0).collect();
		let original = samples.clone();
		assert_eq!(listener.process(&mut samples), original);
		switches.night_mode.store(true, Ordering::Relaxed);
		assert_ne!(listener.process(&mut samples), original);
	}

	#[test]
	fn surround_becomes_stereo_with_and_without_headphones() {
		let context = context(
			AudioChannels::Stereo,
			Listening {
				headphone_surround: true,
				..Default::default()
			},
		);
		let switches = Arc::new(ListeningSwitches::new(&context));
		assert!(switches.surround_capture() && !switches.surround_stream());
		let mut listener = Listener::new(switches.clone(), &context);
		// Sound from the left side only, for longer than it takes around the head.
		let captured: Vec<f32> = (0..240).flat_map(|_| [0., 0., 0., 0., 0., 0., 0.5, 0.]).collect();
		let right = |samples: &[f32]| {
			samples
				.iter()
				.skip(1)
				.step_by(2)
				.fold(0f32, |peak, s| peak.max(s.abs()))
		};
		let rendered = listener.process(&mut captured.clone()).to_vec();
		assert_eq!(rendered.len(), 480);
		assert!(right(&rendered) > 0.0, "the far ear hears it too");
		switches.headphone_surround.store(false, Ordering::Relaxed);
		assert_eq!(right(listener.process(&mut captured.clone())), 0.0);
	}
}
