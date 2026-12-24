//! Collects the graph's mix into the encoder's frames.

use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::TrySendError;

use super::{CYCLE_FRAMES, fold};
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::MediaDemand;
use crate::session::stream::audio::{AudioChannels, AudioFrame, AudioFrameSender};
use crate::session::stream::counters::StreamCounters;

/// Where a stream's frames go.
pub(in crate::session::stream::audio) struct MixOutput {
	pub generation: AuthorizationGeneration,
	pub frame_tx: AudioFrameSender,
	/// Frames the encoder is done with.
	pub frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
	/// Whether a client wants encoded audio.
	pub demand: MediaDemand,
	/// Counts underruns for management telemetry.
	pub counters: Arc<StreamCounters>,
}

/// The mix on its way to the encoder. Before the stream starts, and while no
/// client listens, it goes nowhere; the applications play on.
pub(super) struct Mix {
	output: Option<MixOutput>,
	channels: AudioChannels,
	/// Interleaved samples in a frame: one cycle or more.
	frame_len: usize,
	/// The frame that is being filled. Its last cycle is this tick's, once a
	/// sink gave some of it.
	filling: Option<AudioFrame>,
	/// A sink gave some of this tick's cycle.
	begun: bool,
	/// This tick's cycle is complete.
	complete: bool,
	/// The sinks that still owe a mix for this tick.
	expected: usize,
	/// The last tick with something to play got all of it in time.
	flowing: bool,
	spare: Option<AudioFrame>,
	epoch: Instant,
}

impl Mix {
	pub fn new(channels: AudioChannels) -> Self {
		Self {
			output: None,
			channels,
			frame_len: 0,
			filling: None,
			begun: false,
			complete: true,
			expected: 0,
			flowing: false,
			spare: None,
			epoch: Instant::now(),
		}
	}

	pub fn start(&mut self, output: MixOutput) {
		self.output = Some(output);
		self.epoch = Instant::now();
	}

	/// Start the epoch of `generation`, with frames of `frame_len` samples.
	pub fn begin_epoch(&mut self, generation: AuthorizationGeneration, channels: AudioChannels, frame_len: usize) {
		self.discard();
		self.channels = channels;
		self.frame_len = frame_len;
		self.complete = true;
		self.flowing = false;
		if let Some(output) = &mut self.output {
			output.generation = generation;
		}
	}

	fn discard(&mut self) {
		self.spare = self.filling.take().or(self.spare.take());
		self.begun = false;
	}

	fn cycle_len(&self) -> usize {
		CYCLE_FRAMES * self.channels as usize
	}

	/// A sink's mix of this tick, in its own layout. What comes after the tick
	/// was completed without it is dropped, so that the client's delay does not
	/// grow.
	pub fn push(&mut self, samples: &[f32], channels: AudioChannels) {
		self.expected = self.expected.saturating_sub(1);
		if self.complete {
			return;
		}
		let layout = self.channels;
		if let Some(cycle) = self.cycle() {
			fold::add(samples, channels, cycle, layout);
		}
		if self.expected == 0 {
			self.flowing = true;
			self.finish();
		}
	}

	/// A tick of the clock, before its cycle, which `playing` sinks take part in.
	/// The last one goes out as it is if a mix is missing, with silence if none
	/// came: nothing plays, or the applications were late.
	pub fn tick(&mut self, playing: usize) {
		if !self.complete {
			if self.expected > 0
				&& playing > 0
				&& std::mem::take(&mut self.flowing)
				&& let Some(output) = &self.output
				&& output.demand.wanted()
			{
				output.counters.record_audio_underrun();
			}
			self.finish();
		}
		self.flowing &= playing > 0;
		self.expected = playing;
		self.complete = false;
	}

	/// This tick's part of the frame, silent at first; `None` if nobody listens.
	fn cycle(&mut self) -> Option<&mut [f32]> {
		let output = self.output.as_ref().filter(|output| output.demand.wanted())?;
		let cycle_len = self.cycle_len();
		if self.filling.is_none() {
			let mut frame = output
				.frame_recycle_rx
				.try_recv()
				.ok()
				.or_else(|| self.spare.take())
				.unwrap_or_else(|| AudioFrame {
					buf: Vec::new(),
					generation: output.generation,
					capture_ts_ms: 0,
				});
			frame.buf.clear();
			frame.generation = output.generation;
			frame.capture_ts_ms = self.epoch.elapsed().as_millis() as u64;
			self.filling = Some(frame);
		}
		let frame = &mut self.filling.as_mut()?.buf;
		if !std::mem::replace(&mut self.begun, true) {
			frame.resize(frame.len() + cycle_len, 0.0);
		}
		let start = frame.len() - cycle_len;
		Some(&mut frame[start..])
	}

	/// Complete this tick, and send the frame once it is full.
	fn finish(&mut self) {
		self.complete = true;
		if self.cycle().is_none() {
			return self.discard();
		}
		self.begun = false;
		if let Some(frame) = self.filling.take_if(|frame| frame.buf.len() >= self.frame_len)
			&& let Some(output) = &self.output
			&& let Err(TrySendError::Full(frame)) = output.frame_tx.try_send(frame)
		{
			// The encoder is behind: keep the allocation.
			self.spare = Some(frame);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::audio::{AudioFrameReceiver, audio_frame_channel};

	/// Samples in a stereo cycle.
	const CYCLE: usize = CYCLE_FRAMES * 2;

	struct Encoder {
		frames: AudioFrameReceiver,
		_recycle: crossbeam_channel::Sender<AudioFrame>,
		demand: MediaDemand,
		counters: Arc<StreamCounters>,
	}

	impl Encoder {
		/// The level of each frame's first and last sample.
		fn received(&self) -> Vec<(f32, f32)> {
			std::iter::from_fn(|| self.frames.try_recv().ok())
				.map(|frame| (frame.buf[0], *frame.buf.last().unwrap()))
				.collect()
		}

		fn underruns(&self) -> u64 {
			self.counters.take().audio_underruns
		}
	}

	/// Stereo in frames of this many cycles.
	fn mix(cycles: usize) -> (Mix, Encoder) {
		let (frame_tx, frames) = audio_frame_channel(16);
		let (recycle, frame_recycle_rx) = crossbeam_channel::bounded(3);
		let encoder = Encoder {
			frames,
			_recycle: recycle,
			demand: MediaDemand::new(),
			counters: Default::default(),
		};
		let mut mix = Mix::new(AudioChannels::Stereo);
		let generation = AuthorizationGeneration::new(1);
		mix.start(MixOutput {
			generation,
			frame_tx,
			frame_recycle_rx,
			demand: encoder.demand.clone(),
			counters: encoder.counters.clone(),
		});
		mix.begin_epoch(generation, AudioChannels::Stereo, cycles * CYCLE);
		(mix, encoder)
	}

	#[test]
	fn each_tick_sends_its_mix_or_silence() {
		let (mut mix, encoder) = mix(1);
		mix.tick(0);
		mix.push(&[0.5; CYCLE], AudioChannels::Stereo);
		mix.tick(1);
		assert_eq!(encoder.received(), [(0.5, 0.5)]);
		// Nothing plays any more.
		mix.tick(0);
		mix.tick(0);
		assert_eq!(encoder.received(), [(0.0, 0.0); 2]);
		assert_eq!(encoder.underruns(), 0);
	}

	#[test]
	fn a_late_mix_adds_no_frame_and_counts_once() {
		let (mut mix, encoder) = mix(1);
		mix.tick(1);
		mix.push(&[0.1; CYCLE], AudioChannels::Stereo);
		// Two ticks without a mix, which then comes twice in one.
		mix.tick(1);
		mix.tick(1);
		mix.tick(1);
		mix.push(&[0.2; CYCLE], AudioChannels::Stereo);
		mix.push(&[0.3; CYCLE], AudioChannels::Stereo);
		assert_eq!(encoder.received(), [(0.1, 0.1), (0.0, 0.0), (0.0, 0.0), (0.2, 0.2)]);
		assert_eq!(encoder.underruns(), 1);
		mix.tick(1);
		mix.push(&[0.4; CYCLE], AudioChannels::Stereo);
		assert_eq!(encoder.received(), [(0.4, 0.4)]);
	}

	/// An application may still play into the output of an earlier layout.
	#[test]
	fn the_mixes_of_all_sinks_make_one_frame() {
		let (mut mix, encoder) = mix(1);
		mix.tick(2);
		mix.push(&[0.1; CYCLE], AudioChannels::Stereo);
		assert!(encoder.received().is_empty(), "the other sink's mix is not here yet");
		mix.push(&[0.1; CYCLE_FRAMES * 6], AudioChannels::Surround51);
		let frames = encoder.received();
		assert_eq!(frames.len(), 1);
		assert!((frames[0].0 - (0.2 + 0.1 * (2.5 * std::f32::consts::FRAC_1_SQRT_2))).abs() < 1e-5);
		// One of them is late.
		mix.tick(2);
		mix.push(&[0.3; CYCLE], AudioChannels::Stereo);
		mix.tick(2);
		assert_eq!(encoder.received(), [(0.3, 0.3)]);
		assert_eq!(encoder.underruns(), 1);
	}

	#[test]
	fn a_longer_packet_holds_two_cycles() {
		let (mut mix, encoder) = mix(2);
		for level in [0.1, 0.2, 0.3] {
			mix.tick(1);
			mix.push(&[level; CYCLE], AudioChannels::Stereo);
		}
		assert_eq!(encoder.received(), [(0.1, 0.2)]);
		mix.tick(0);
		mix.tick(0);
		assert_eq!(encoder.received(), [(0.3, 0.0)]);
	}

	#[test]
	fn nothing_reaches_the_encoder_without_a_listener() {
		let (mut mix, encoder) = mix(2);
		mix.tick(1);
		mix.push(&[0.4; CYCLE], AudioChannels::Stereo);
		encoder.demand.set(false);
		for _ in 0..3 {
			mix.tick(1);
			mix.push(&[0.5; CYCLE], AudioChannels::Stereo);
			mix.tick(1);
		}
		assert!(encoder.received().is_empty());
		encoder.demand.set(true);
		for _ in 0..2 {
			mix.tick(1);
			mix.push(&[0.6; CYCLE], AudioChannels::Stereo);
		}
		assert!(!encoder.received().contains(&(0.4, 0.6)), "nothing old");
	}

	#[test]
	fn a_new_epoch_has_its_layout_and_no_old_samples() {
		let (mut mix, encoder) = mix(2);
		mix.tick(1);
		mix.push(&[0.1; CYCLE], AudioChannels::Stereo);
		let generation = AuthorizationGeneration::new(2);
		mix.begin_epoch(generation, AudioChannels::Surround51, CYCLE_FRAMES * 6);
		mix.tick(1);
		mix.push(&[0.5; CYCLE_FRAMES * 6], AudioChannels::Surround51);
		let frame = encoder.frames.try_recv().unwrap();
		assert_eq!((frame.generation, frame.buf), (generation, vec![0.5; CYCLE_FRAMES * 6]));
		assert!(encoder.frames.try_recv().is_err());
	}
}
