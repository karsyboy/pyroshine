//! Which stage of the pipeline lost a stream's time, for a client that asks
//! (Rubylight's Stream Doctor), and the remedy it may try.
//!
//! The pipeline measures every frame anyway. They are only kept while a client
//! asks, so a stream that nobody examines pays nothing.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

use super::error::SessionError;
use super::ids::AuthorizationGeneration;
use super::manager::SessionManager;
use super::stream::video::pipeline_rates::Rates;
use super::stream::video::{FrameStats, VideoStreamContext};

/// The time an examination looks back.
pub(crate) const WINDOW: Duration = Duration::from_secs(30);
/// Frames are kept this long after the last question.
const PATIENCE: Duration = Duration::from_secs(60);
/// The pipeline's rates are those of at least this time.
const RATES_WINDOW: Duration = Duration::from_secs(1);

pub(crate) const STAGES: [&str; 5] = ["capture", "convert", "encode", "packetize", "send"];

/// A frame's microseconds in each of [`STAGES`].
type Stages = [u32; STAGES.len()];

/// `None` for a repeated frame, which has no new content that could be late.
fn stages(frame: &FrameStats) -> Option<Stages> {
	frame.content_time?;
	Some(
		[
			frame.content_age + frame.channel_wait,
			frame.import + frame.convert.saturating_sub(frame.slot_wait) + frame.submit,
			// The input slot is held by the encoder's earlier frames.
			frame.slot_wait + frame.encode_wait,
			frame.packetize + frame.enqueue,
			frame.send,
		]
		.map(|time| u32::try_from(time.as_micros()).unwrap_or(u32::MAX)),
	)
}

/// Where late frames lost time, compared with the stream's usual frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Losses {
	pub frames: usize,
	/// At least half a frame later than usual.
	pub late: usize,
	pub lost_us: [u64; STAGES.len()],
	/// The stage that lost most, as an index into [`STAGES`]; `None` if all
	/// together lost less than a frame.
	pub dominant: Option<usize>,
}

fn losses(frames: &[Stages], fps: u32) -> Losses {
	if frames.is_empty() {
		return Losses::default();
	}
	let median = |mut values: Vec<u64>| {
		let middle = values.len() / 2;
		*values.select_nth_unstable(middle).1
	};
	let total = |frame: &Stages| frame.iter().map(|time| u64::from(*time)).sum::<u64>();
	let usual: [u64; STAGES.len()] =
		std::array::from_fn(|stage| median(frames.iter().map(|frame| frame[stage].into()).collect()));
	let usual_total = median(frames.iter().map(total).collect());
	let interval = 1_000_000 / u64::from(fps.max(1));
	let mut losses = Losses {
		frames: frames.len(),
		..Default::default()
	};
	for frame in frames.iter().filter(|frame| total(frame) >= usual_total + interval / 2) {
		losses.late += 1;
		for (stage, time) in frame.iter().enumerate() {
			losses.lost_us[stage] += u64::from(*time).saturating_sub(usual[stage]);
		}
	}
	if losses.lost_us.iter().sum::<u64>() >= interval {
		losses.dominant = (0..STAGES.len()).max_by_key(|stage| losses.lost_us[*stage]);
	}
	losses
}

/// What the pipeline runs with.
#[derive(Clone, Debug)]
pub(crate) struct EncoderFacts {
	pub backend: &'static str,
	pub context: VideoStreamContext,
	pub bitrate_kbps: u32,
}

/// A client's stream, as the session manager sees it.
pub(crate) struct StreamFacts {
	pub generation: AuthorizationGeneration,
	pub encoder: EncoderFacts,
	/// What the pipeline counted.
	pub counts: [u64; 5],
	pub problems: Vec<&'static str>,
}

/// A lower bitrate that the client tries. It ends with the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Trial {
	pub id: String,
	pub applied_kbps: u32,
	pub previous_kbps: u32,
}

pub(crate) struct Examination {
	pub encoder: EncoderFacts,
	pub losses: Losses,
	pub fec_percent: u8,
	pub rates: Option<Rates>,
	pub trial: Option<Trial>,
	/// What is wrong with the stream now, by Rubylight's names.
	pub problems: Vec<&'static str>,
}

#[derive(Default)]
struct State {
	/// The stream this is about.
	generation: Option<AuthorizationGeneration>,
	/// A task fills `frames` until nobody has asked for a while.
	collecting: bool,
	asked: Option<Instant>,
	frames: VecDeque<(Instant, Stages)>,
	fec_percent: u8,
	/// When the pipeline's counters were read, and what they said.
	counted: Option<(Instant, [u64; 5])>,
	rates: Option<Rates>,
	trial: Option<Trial>,
	trials: u32,
}

/// The examination of the running stream.
#[derive(Clone, Default)]
pub(crate) struct StreamDoctor(Arc<Mutex<State>>);

impl StreamDoctor {
	fn state(&self) -> std::sync::MutexGuard<'_, State> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The state for the stream `generation`; an earlier one's is forgotten.
	fn of(&self, generation: AuthorizationGeneration) -> std::sync::MutexGuard<'_, State> {
		let mut state = self.state();
		if state.generation != Some(generation) {
			*state = State {
				generation: Some(generation),
				collecting: state.collecting,
				..Default::default()
			};
		}
		state
	}

	fn examine(&self, stream: StreamFacts, frames: impl FnOnce() -> broadcast::Receiver<FrameStats>) -> Examination {
		let StreamFacts {
			generation,
			encoder,
			counts,
			problems,
		} = stream;
		let now = Instant::now();
		let mut state = self.of(generation);
		state.asked = Some(now);
		if !std::mem::replace(&mut state.collecting, true) {
			state.frames.clear();
			tokio::spawn(self.clone().collect(frames()));
		}
		match state.counted {
			Some((since, before)) if now.duration_since(since) >= RATES_WINDOW => {
				state.rates = Some(Rates::between(now.duration_since(since), &before, &counts));
				state.counted = Some((now, counts));
			},
			Some(_) => {},
			None => state.counted = Some((now, counts)),
		}
		state.forget_old(now);
		let frames: Vec<Stages> = state.frames.iter().map(|(_, stages)| *stages).collect();
		let (fec_percent, rates, trial) = (state.fec_percent, state.rates, state.trial.clone());
		// Sorting thousands of frames must not hold up the collector.
		drop(state);
		Examination {
			losses: losses(&frames, encoder.context.fps),
			encoder,
			fec_percent,
			rates,
			trial,
			problems,
		}
	}

	async fn collect(self, mut frames: broadcast::Receiver<FrameStats>) {
		loop {
			let frame = tokio::time::timeout(PATIENCE, frames.recv()).await;
			let now = Instant::now();
			let mut state = self.state();
			let forgotten = state.asked.is_none_or(|asked| now.duration_since(asked) >= PATIENCE);
			if forgotten || matches!(frame, Ok(Err(broadcast::error::RecvError::Closed))) {
				state.collecting = false;
				state.frames = VecDeque::new();
				return;
			}
			if let Ok(Ok(frame)) = frame {
				state.fec_percent = frame.fec_percentage;
				if let Some(stages) = stages(&frame) {
					state.frames.push_back((now, stages));
				}
				state.forget_old(now);
			}
		}
	}

	/// Remember that the client lowered the bitrate of the stream `generation`.
	fn tried(&self, generation: AuthorizationGeneration, applied_kbps: u32, previous_kbps: u32) {
		let mut state = self.of(generation);
		state.trials += 1;
		state.trial = Some(Trial {
			id: format!("t-{}", state.trials),
			applied_kbps,
			previous_kbps,
		});
	}

	fn undone(&self, generation: AuthorizationGeneration) {
		self.of(generation).trial = None;
	}
}

impl State {
	fn forget_old(&mut self, now: Instant) {
		while self
			.frames
			.front()
			.is_some_and(|(at, _)| now.duration_since(*at) > WINDOW)
		{
			self.frames.pop_front();
		}
	}
}

impl SessionManager {
	/// The stream that `client` receives; `None` without one.
	pub(crate) async fn examine_stream(&self, client: &str) -> Option<Examination> {
		let stream = self.stream_facts(client).await?;
		Some(self.doctor.examine(stream, || self.frame_stats_receiver()))
	}

	/// Remember a bitrate that `client` tries for its stream, or with `None` that
	/// it took the last one back.
	pub(crate) async fn note_trial(&self, client: &str, kbps: Option<(u32, u32)>) -> Result<(), SessionError> {
		let stream = self.stream_facts(client).await.ok_or(SessionError::NoSession)?;
		let generation = stream.generation;
		match kbps {
			Some((applied, previous)) => self.doctor.tried(generation, applied, previous),
			None => self.doctor.undone(generation),
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const USUAL: Stages = [4000, 500, 3000, 200, 2000];

	#[test]
	fn late_frames_are_blamed_on_the_stage_that_was_slower_than_usual() {
		let mut frames = vec![USUAL; 95];
		assert_eq!(losses(&frames, 60).late, 0);
		// Half a frame at 60 FPS is 8.3 ms.
		frames.push([4000, 500, 11_000, 200, 2000]);
		let nearly = losses(&frames, 60);
		assert_eq!((nearly.late, nearly.dominant), (0, None));
		frames.push([5000, 500, 23_000, 200, 2000]);
		let slow = losses(&frames, 60);
		assert_eq!((slow.frames, slow.late), (97, 1));
		assert_eq!(slow.lost_us, [1000, 0, 20_000, 0, 0]);
		assert_eq!(slow.dominant.map(|stage| STAGES[stage]), Some("encode"));
		// A little is no finding.
		frames.pop();
		frames.push([4000, 500, 3000, 200, 11_000]);
		let little = losses(&frames, 60);
		assert_eq!((little.late, little.dominant), (1, None));
		assert_eq!(losses(&[], 60), Losses::default());
	}

	#[test]
	fn a_frames_time_is_split_by_who_had_it() {
		let ms = Duration::from_millis;
		let mut frame = FrameStats {
			content_time: Some(Instant::now()),
			content_age: ms(1),
			channel_wait: ms(2),
			import: ms(3),
			convert: ms(9),
			slot_wait: ms(4),
			submit: ms(1),
			encode_wait: ms(5),
			packetize: ms(1),
			enqueue: ms(1),
			send: ms(6),
			..Default::default()
		};
		assert_eq!(stages(&frame), Some([3000, 9000, 9000, 2000, 6000]));
		frame.content_time = None;
		assert_eq!(stages(&frame), None, "repeated");
	}

	#[tokio::test]
	async fn frames_are_kept_only_while_somebody_asks_and_belong_to_one_stream() {
		let doctor = StreamDoctor::default();
		let (tx, _) = broadcast::channel(8);
		let ask = |generation, counts| {
			let encoder = EncoderFacts {
				backend: "vulkan",
				context: VideoStreamContext {
					fps: 60,
					..Default::default()
				},
				bitrate_kbps: 20_000,
			};
			let stream = StreamFacts {
				generation: AuthorizationGeneration::new(generation),
				encoder,
				counts,
				problems: Vec::new(),
			};
			doctor.examine(stream, || tx.subscribe())
		};
		let send = async || {
			let frame = FrameStats {
				content_time: Some(Instant::now()),
				fec_percentage: 20,
				..Default::default()
			};
			let _ = tx.send(frame);
			tokio::time::sleep(Duration::from_millis(20)).await;
		};
		send().await;
		assert_eq!(tx.receiver_count(), 0, "nobody asked");
		assert_eq!(ask(1, [0; 5]).losses.frames, 0);
		send().await;
		let seen = ask(1, [0; 5]);
		assert_eq!((seen.losses.frames, seen.fec_percent, tx.receiver_count()), (1, 20, 1));
		assert_eq!(seen.rates, None, "too soon");
		doctor.tried(AuthorizationGeneration::new(1), 16_000, 20_000);
		assert_eq!(ask(1, [0; 5]).trial.unwrap().id, "t-1");

		let next = ask(2, [0; 5]);
		assert_eq!((next.losses.frames, next.trial), (0, None));
		send().await;
		assert_eq!((ask(2, [0; 5]).losses.frames, tx.receiver_count()), (1, 1));

		doctor.state().asked = Instant::now().checked_sub(PATIENCE);
		send().await;
		assert_eq!(tx.receiver_count(), 0, "forgotten");
		ask(2, [0; 5]);
		assert_eq!(tx.receiver_count(), 1);
	}
}
