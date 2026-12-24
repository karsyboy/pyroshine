//! The session's sound server against real clients: PulseAudio's and
//! PipeWire's own tools. Everything here needs `pipewire`, WirePlumber 0.5 and
//! those tools, and plays into the private server only.

use std::f32::consts::TAU;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use super::*;
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::MediaDemand;
use crate::session::stream::audio::{AudioFrame, AudioFrameReceiver, audio_frame_channel};
use crate::session::stream::counters::StreamCounters;

const ENABLED: &str = "MOONSHINE_TEST_PIPEWIRE";
const SECOND: Duration = Duration::from_secs(1);
/// What a player gets to be heard, or a daemon to react, on a busy machine.
const PATIENCE: Duration = Duration::from_secs(5);

/// A streaming session's sound server, and the client's side of it.
struct Session {
	directory: tempfile::TempDir,
	sockets: AudioSockets,
	frames: AudioFrameReceiver,
	recycle: Sender<AudioFrame>,
	commands: Sender<AudioReconfigure>,
	stop: ShutdownManager<SessionShutdownReason>,
	demand: MediaDemand,
	counters: Arc<StreamCounters>,
	feed: MicrophoneFeed,
	generation: AuthorizationGeneration,
	channels: AudioChannels,
	packet_ms: u32,
}

/// The loudest sample of each channel.
fn peaks(frame: &AudioFrame, channels: AudioChannels) -> Vec<f32> {
	let mut peaks = vec![0f32; channels as usize];
	for samples in frame.buf.chunks(channels as usize) {
		for (peak, sample) in peaks.iter_mut().zip(samples) {
			*peak = peak.max(sample.abs());
		}
	}
	peaks
}

impl Session {
	fn start(channels: AudioChannels, packet_ms: u32) -> Self {
		assert!(std::env::var_os(ENABLED).is_some(), "set {ENABLED}=1");
		let directory = tempfile::tempdir().unwrap();
		let stop = ShutdownManager::new();
		let feed = MicrophoneFeed::default();
		// Applications start before the client negotiated its stream.
		let server = SessionAudio::launch(
			directory.path(),
			AudioChannels::Stereo,
			Some(feed.clone()),
			stop.clone(),
		)
		.unwrap();
		let sockets = server.sockets().clone();
		let (frame_tx, frames) = audio_frame_channel(3);
		let (recycle, frame_recycle_rx) = crossbeam_channel::bounded(3);
		let (commands, reconfigure_rx) = crossbeam_channel::unbounded();
		let (demand, counters) = (MediaDemand::new(), Arc::new(StreamCounters::default()));
		let generation = AuthorizationGeneration::new(1);
		server
			.stream(SessionStream {
				channels,
				packet_duration_ms: packet_ms,
				output: MixOutput {
					generation,
					frame_tx,
					frame_recycle_rx,
					demand: demand.clone(),
					counters: counters.clone(),
				},
				reconfigure_rx,
			})
			.unwrap();
		Self {
			directory,
			sockets,
			frames,
			recycle,
			commands,
			stop,
			demand,
			counters,
			feed,
			generation,
			channels,
			packet_ms,
		}
	}

	/// A client program in the application's environment.
	fn command(&self, program: &str) -> Command {
		let mut command = Command::new(program);
		command
			.env("PULSE_SERVER", format!("unix:{}", self.sockets.pulse.display()))
			.env("PIPEWIRE_REMOTE", &self.sockets.pipewire)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null());
		command
	}

	fn output(&self, program: &str, arguments: &[&str]) -> String {
		let output = self
			.command(program)
			.args(arguments)
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.output()
			.unwrap();
		assert!(output.status.success(), "{program} {arguments:?}: {output:?}");
		String::from_utf8_lossy(&output.stdout).into_owned()
	}

	/// Take frames until `accept` likes the peaks of one.
	fn hear(&self, patience: Duration, mut accept: impl FnMut(&[f32]) -> bool) -> Option<Vec<f32>> {
		let deadline = Instant::now() + patience;
		while Instant::now() < deadline {
			let frame = self.frames.recv_timeout(SECOND).expect("the clock goes on");
			let current = frame.generation == self.generation;
			if current {
				assert_eq!(
					frame.buf.len(),
					packet_len(self.channels, self.packet_ms),
					"a frame of its epoch's format"
				);
			}
			let peaks = current.then(|| peaks(&frame, self.channels));
			let _ = self.recycle.try_send(frame);
			if let Some(peaks) = peaks
				&& accept(&peaks)
			{
				return Some(peaks);
			}
		}
		None
	}

	fn audible(&self) -> bool {
		self.hear(PATIENCE, |peaks| peaks[0] > 0.3 && peaks[1] > 0.3).is_some()
	}

	/// The next client's epoch. Only a changed format reaches the sink.
	fn reconnect(&mut self, channels: AudioChannels, packet_ms: u32) {
		self.generation = AuthorizationGeneration::new(self.generation.get() + 1);
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.commands
			.send(AudioReconfigure {
				generation: self.generation,
				reconfigure_capture: (channels, packet_ms) != (self.channels, self.packet_ms),
				channels,
				packet_duration_ms: packet_ms,
				applied,
			})
			.unwrap();
		(self.channels, self.packet_ms) = (channels, packet_ms);
		waiting.blocking_recv().unwrap().unwrap();
	}

	/// Applications find this layout from now on.
	fn wait_for_layout(&mut self, channels: AudioChannels) {
		if channels != self.channels {
			self.reconnect(channels, self.packet_ms);
		}
		let started = Instant::now();
		let expected = match channels {
			AudioChannels::Stereo => "moonshine",
			AudioChannels::Surround51 => "moonshine-51",
			AudioChannels::Surround71 => "moonshine-71",
			AudioChannels::Surround714 => "moonshine-714",
		};
		while self.output("pactl", &["get-default-sink"]).trim() != expected {
			assert!(started.elapsed() < PATIENCE, "{expected} becomes the default output");
			let _ = self.hear(SECOND / 50, |_| false);
		}
	}

	fn stop(self) {
		self.stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		wait_stopped(&self.stop);
	}
}

/// The session's shutdown completes in bounded time.
fn wait_stopped(stop: &ShutdownManager<SessionShutdownReason>) {
	tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.build()
		.unwrap()
		.block_on(async {
			tokio::time::timeout(PATIENCE, stop.wait_shutdown_complete())
				.await
				.expect("the sound server stops with the session")
		});
}

/// A client program, ended with the test.
struct Client(Child);

impl Client {
	fn alive(&mut self) -> bool {
		self.0.try_wait().unwrap().is_none()
	}
}

impl Drop for Client {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

/// A stereo tone at half scale.
fn write_tone(path: &Path, seconds: u32) {
	let frames = CAPTURE_SAMPLE_RATE * seconds;
	let mut wav = Vec::new();
	wav.extend_from_slice(b"RIFF");
	wav.extend_from_slice(&(36 + frames * 4).to_le_bytes());
	wav.extend_from_slice(b"WAVEfmt ");
	wav.extend_from_slice(&16u32.to_le_bytes());
	wav.extend_from_slice(&1u16.to_le_bytes());
	wav.extend_from_slice(&2u16.to_le_bytes());
	wav.extend_from_slice(&CAPTURE_SAMPLE_RATE.to_le_bytes());
	wav.extend_from_slice(&(CAPTURE_SAMPLE_RATE * 4).to_le_bytes());
	wav.extend_from_slice(&4u16.to_le_bytes());
	wav.extend_from_slice(&16u16.to_le_bytes());
	wav.extend_from_slice(b"data");
	wav.extend_from_slice(&(frames * 4).to_le_bytes());
	for n in 0..frames {
		let sample = ((n as f32 * 440.0 / CAPTURE_SAMPLE_RATE as f32 * TAU).sin() * 16_384.0) as i16;
		wav.extend_from_slice(&[sample.to_le_bytes(); 2].concat());
	}
	std::fs::write(path, wav).unwrap();
}

/// Every kind of client keeps playing through reconnects with each change of
/// format, in the format the new client negotiated.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5, pacat and pw-play: MOONSHINE_TEST_PIPEWIRE=1"]
fn applications_play_on_across_reconnects() {
	use AudioChannels::*;
	// SDL's players show what games do; the others always come with PipeWire.
	let players = ["pacat", "pw-play", "aplay", "ffplay", "ffplay with PipeWire"];
	for name in players {
		let player = name.split(' ').next().unwrap();
		if which::which(player).is_err() {
			eprintln!("{player} is not installed");
			continue;
		}
		let mut session = Session::start(Stereo, 5);
		let tone = session.directory.path().join("tone.wav");
		write_tone(&tone, 60);
		let mut command = session.command(player);
		match name {
			"pacat" => command.args(["--playback", "--file-format=wav"]),
			"ffplay" => command.arg("-nodisp").env("SDL_AUDIODRIVER", "pulseaudio"),
			"ffplay with PipeWire" => command.arg("-nodisp").env("SDL_AUDIODRIVER", "pipewire"),
			_ => &mut command,
		};
		let mut client = Client(command.arg(&tone).spawn().unwrap());
		assert!(session.audible(), "{name} is heard");
		for (channels, packet_ms) in [
			(Stereo, 5),
			(Stereo, 10),
			(Surround51, 10),
			(Surround71, 5),
			(Surround71, 10),
			(Stereo, 5),
			(Surround714, 5),
		] {
			session.demand.set(false);
			std::thread::sleep(Duration::from_millis(100));
			session.reconnect(channels, packet_ms);
			session.demand.set(true);
			let resumed = Instant::now();
			assert!(session.audible(), "{name} is heard in {channels} at {packet_ms} ms");
			eprintln!(
				"{name}: heard {:?} after the change to {channels} at {packet_ms} ms",
				resumed.elapsed()
			);
			// The old output is gone by now.
			session.hear(SECOND / 2, |_| false);
			assert!(
				session.audible(),
				"{name} is still heard in {channels} at {packet_ms} ms"
			);
			assert!(client.alive(), "{name} keeps running");
		}
		// Clients that come and go faster than old outputs do.
		for channels in [Surround71, Stereo, Surround51] {
			session.reconnect(channels, 5);
			session.hear(ANNOUNCED_FOR / 4, |_| false);
		}
		session.hear(SECOND / 2, |_| false);
		assert!(session.audible(), "{name} is heard after quick reconnects");
		session.stop();
	}
}

/// `pacat` with raw 32-bit float samples from `frame`, repeated.
fn pacat(
	session: &Session,
	arguments: &[&str],
	frame: Vec<f32>,
	frames: usize,
) -> (Client, std::thread::JoinHandle<()>) {
	let mut child = session
		.command("pacat")
		.args(["--playback", "--raw", "--format=float32le"])
		.arg(format!("--channels={}", frame.len()))
		.args(arguments)
		.stdin(Stdio::piped())
		.spawn()
		.unwrap();
	let mut input = child.stdin.take().unwrap();
	let writer = std::thread::spawn(move || {
		let frame: Vec<u8> = frame.iter().flat_map(|sample| sample.to_le_bytes()).collect();
		let block = frame.repeat(480);
		let mut left = frames;
		while left > 0 {
			let now = left.min(480);
			if std::io::Write::write_all(&mut input, &block[..now * frame.len()]).is_err() {
				break;
			}
			left -= now;
		}
	});
	(Client(child), writer)
}

const POSITIONS: [&str; 12] = [
	"front-left",
	"front-right",
	"front-center",
	"lfe",
	"rear-left",
	"rear-right",
	"side-left",
	"side-right",
	"top-front-left",
	"top-front-right",
	"top-rear-left",
	"top-rear-right",
];

/// Channels go to the speakers they name, whatever their order; a stream with
/// fewer channels than the sink plays from its own speakers only, and one with
/// more folds into the nearest.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and pacat: MOONSHINE_TEST_PIPEWIRE=1"]
fn channels_reach_their_speakers() {
	use AudioChannels::*;
	let sink_order = |channels: usize| POSITIONS[..channels].join(",");
	let alsa_51 = "front-left,front-right,rear-left,rear-right,front-center,lfe".to_owned();
	// Levels per channel, and what the sink's channels then hold.
	let mut cases = vec![
		(Stereo, sink_order(2), vec![0.2, 0.4], vec![0.2, 0.4]),
		(
			Surround51,
			sink_order(6),
			vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
			vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
		),
		(
			Surround71,
			sink_order(8),
			vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
			vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
		),
		(
			Surround51,
			alsa_51,
			vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
			vec![0.1, 0.2, 0.5, 0.6, 0.3, 0.4],
		),
	];
	for channels in [Surround51, Surround71, Surround714] {
		let mut heard = vec![0.2, 0.4];
		heard.resize(channels as usize, 0.0);
		cases.push((channels, sink_order(2), vec![0.2, 0.4], heard));
		let mut heard = vec![0.3, 0.3];
		heard.resize(channels as usize, 0.0);
		cases.push((channels, "mono".into(), vec![0.3], heard));
	}
	let mut session = Session::start(Stereo, 5);
	for (channels, map, levels, expected) in cases {
		session.wait_for_layout(channels);
		let map_argument = format!("--channel-map={map}");
		let (_client, _writer) = pacat(&session, &[&map_argument, "--rate=48000"], levels, 48_000 * 60);
		let close = |peaks: &[f32]| {
			peaks
				.iter()
				.zip(&expected)
				.all(|(peak, level)| (peak - level).abs() < 0.02)
		};
		let mut last = Vec::new();
		let heard = session.hear(PATIENCE, |peaks| {
			last = peaks.to_vec();
			close(peaks)
		});
		assert!(
			heard.is_some(),
			"{map} into {channels} gave {last:?} instead of {expected:?}"
		);
	}
	session.wait_for_layout(Stereo);
	const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
	let folded = [
		(1.0, 0.0),
		(0.0, 1.0),
		(G, G),
		(G / 2.0, G / 2.0),
		(G, 0.0),
		(0.0, G),
		(G, 0.0),
		(0.0, G),
	];
	for channels in [6, 8] {
		let map_argument = format!("--channel-map={}", sink_order(channels));
		for (channel, (left, right)) in folded[..channels].iter().enumerate() {
			let mut levels = vec![0.0; channels];
			levels[channel] = 0.4;
			let (_client, _writer) = pacat(&session, &[&map_argument, "--rate=48000"], levels, 48_000 * 60);
			let expected = [0.4 * left, 0.4 * right];
			let close = |peaks: &[f32]| {
				peaks
					.iter()
					.zip(expected)
					.all(|(peak, level)| (peak - level).abs() < 0.01)
			};
			assert!(
				session.hear(PATIENCE, close).is_some(),
				"{} of {channels} into stereo is not {expected:?}",
				POSITIONS[channel]
			);
		}
	}
	session.stop();
}

/// The delay from an application's write to the frame for the encoder, which
/// is the buffer the application asked for plus the server's own share.
#[test]
#[ignore = "measures the latency of the sound server: MOONSHINE_TEST_PIPEWIRE=1"]
fn latency_from_an_application_to_the_encoder() {
	for packet_ms in [5, 10] {
		for latency in [10, 20, 50] {
			let session = Session::start(AudioChannels::Stereo, packet_ms);
			let mut child = session
				.command("pacat")
				.args(["--playback", "--raw", "--format=s16le", "--rate=48000", "--channels=2"])
				.arg(format!("--latency-msec={latency}"))
				.stdin(Stdio::piped())
				.spawn()
				.unwrap();
			let mut input = child.stdin.take().unwrap();
			let _client = Client(child);
			// In real time: a faint sound, and a knock each 100 ms.
			let writer = std::thread::spawn(move || {
				std::thread::sleep(SECOND / 2);
				let start = Instant::now();
				let mut knocks = Vec::new();
				for ms in 0..5000u32 {
					let knock = ms % 100 == 50;
					if knock {
						knocks.push(Instant::now());
					}
					let level: i16 = if knock { 20_000 } else { 1 };
					std::io::Write::write_all(&mut input, &level.to_le_bytes().repeat(96)).unwrap();
					let next = start + Duration::from_millis(u64::from(ms) + 1);
					std::thread::sleep(next.saturating_duration_since(Instant::now()));
				}
				knocks
			});
			let mut heard: Vec<Instant> = Vec::new();
			while !writer.is_finished() {
				if session.hear(SECOND / 10, |peaks| peaks[0] > 0.3).is_some()
					&& heard.last().is_none_or(|last| last.elapsed() > SECOND / 20)
				{
					heard.push(Instant::now());
				}
			}
			let knocks = writer.join().unwrap();
			let mut delays: Vec<Duration> = heard
				.iter()
				.skip(10)
				.filter_map(|at| Some(*at - *knocks.iter().rfind(|knock| *knock <= at)?))
				.collect();
			delays.sort();
			eprintln!(
				"packets of {packet_ms} ms, pacat asks for {latency} ms: {} knocks, median {:?}, 95% {:?}",
				delays.len(),
				delays[delays.len() / 2],
				delays[delays.len() * 95 / 100]
			);
			session.stop();
		}
	}
}

/// Applications see one output and one microphone, both the default, and
/// nothing of this computer's.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5, pactl and pw-dump: MOONSHINE_TEST_PIPEWIRE=1"]
fn the_session_has_no_other_devices() {
	let session = Session::start(AudioChannels::Stereo, 5);
	let list = |kind| session.output("pactl", &["list", "short", kind]);
	let info = session.output("pactl", &["info"]);
	assert!(info.contains("Default Sink: moonshine\n"), "{info}");
	assert!(info.contains("Default Source: moonshine_mic\n"), "{info}");
	assert_eq!(list("sinks").lines().count(), 1, "{}", list("sinks"));
	assert_eq!(list("cards"), "");
	let sources = list("sources");
	assert!(
		sources
			.lines()
			.all(|source| source.contains("moonshine_mic") || source.contains("moonshine.monitor")),
		"{sources}"
	);
	let graph = session.output("pw-dump", &[]);
	assert!(!graph.contains("PipeWire:Interface:Device"), "no device was opened");
	session.stop();
}

/// `pacat` with the four channels of a controller's card, in real time.
fn play_on_card(session: &Session, card: &str, blocks: impl Iterator<Item = [i16; 4]> + Send + 'static) -> Playing {
	let mut child = session
		.command("pacat")
		.args(["--playback", "--raw", "--format=s16le", "--rate=48000", "--channels=4"])
		.args([
			"--channel-map=front-left,front-right,rear-left,rear-right",
			"--latency-msec=10",
		])
		.arg(format!("--device={card}"))
		.stdin(Stdio::piped())
		.spawn()
		.unwrap();
	let mut input = child.stdin.take().unwrap();
	let writer = std::thread::spawn(move || {
		std::thread::sleep(SECOND / 2);
		let start = Instant::now();
		let mut written = Vec::new();
		for (ms, frame) in blocks.enumerate() {
			written.push(Instant::now());
			let frame = frame.map(i16::to_le_bytes);
			if std::io::Write::write_all(&mut input, &frame.as_flattened().repeat(48)).is_err() {
				break;
			}
			let next = start + Duration::from_millis(ms as u64 + 1);
			std::thread::sleep(next.saturating_duration_since(Instant::now()));
		}
		written
	});
	Playing {
		_client: Client(child),
		writer,
	}
}

struct Playing {
	_client: Client,
	/// When each millisecond was written.
	writer: std::thread::JoinHandle<Vec<Instant>>,
}

/// A DualSense's card: what a game plays on it goes to the client's controller,
/// the actuators' part in blocks of 1 ms that do not wait for the session's
/// cycles; its microphone comes back; and the session's own sound stays as it is.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and pacat: MOONSHINE_TEST_PIPEWIRE=1"]
fn a_controllers_sound_card_plays_on_the_clients_controller() {
	use super::pad_card::{CardModel, PadCard};
	use crate::session::stream::control::FeedbackCommand;
	use crate::session::stream::control::input::pad_sound::PadSound;

	const CARD: &str = "usb-Sony_Interactive_Entertainment_DualSense_Wireless_Controller-00";
	let mut session = Session::start(AudioChannels::Stereo, 5);
	let (sound, mut messages) = PadSound::owned(0, true);
	let sound = Arc::new(sound);
	let model = CardModel { edge: false, number: 0 };
	let card = PadCard::new(&session.sockets.pipewire, model, sound.clone()).unwrap();
	let output = format!("alsa_output.{CARD}.analog-surround-40");
	let present = |session: &Session| session.output("pactl", &["list", "short", "sinks"]).contains(&output);
	let started = Instant::now();
	while !present(&session) {
		assert!(started.elapsed() < PATIENCE, "the card appears");
		let _ = session.hear(SECOND / 50, |_| false);
	}
	let is_default = |session: &Session| {
		let info = session.output("pactl", &["info"]);
		assert!(info.contains("Default Sink: moonshine"), "{info}");
		assert!(info.contains("Default Source: moonshine_mic\n"), "{info}");
	};
	is_default(&session);

	// A game with music in the session's output and effects on the controller.
	let (_music, _) = pacat(&session, &[], vec![0.4, 0.4], 48_000 * 60);
	sound.set_haptics(true);
	let knock = |ms: usize| ms % 100 == 50;
	let effects = play_on_card(
		&session,
		&output,
		(0..4000).map(move |ms| {
			let level = if knock(ms) { 20_000 } else { 1 };
			[level / 2, 1, level, level]
		}),
	);
	let (mut haptics, mut speaker, mut arrivals) = (Vec::new(), 0, Vec::new());
	let mut heard = 0;
	let mut reported: Option<Instant> = None;
	while !effects.writer.is_finished() {
		// As the client does.
		if reported.is_none_or(|at| at.elapsed() > SECOND) {
			sound.set_status(1);
			reported = Some(Instant::now());
		}
		while let Ok(message) = messages.try_recv() {
			let FeedbackCommand::PadSound(message) = message else {
				panic!("{message:?}")
			};
			let peak = (message.body.get(12..).unwrap_or_default().as_chunks::<2>().0.iter())
				.map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
				.max();
			match message.kind {
				0x5601 => {
					arrivals.push(Instant::now());
					if peak > Some(10_000) {
						haptics.push(Instant::now());
					}
				},
				0x5533 if peak > Some(5_000) => speaker += 1,
				_ => {},
			}
		}
		while let Ok(frame) = session.frames.try_recv() {
			heard += usize::from(peaks(&frame, AudioChannels::Stereo)[0] > 0.3);
			let _ = session.recycle.try_send(frame);
		}
		std::thread::sleep(Duration::from_micros(200));
	}
	let written = effects.writer.join().unwrap();
	let mut delays: Vec<Duration> = haptics
		.iter()
		.filter_map(|at| {
			let (_, sent) = (written.iter().enumerate()).rfind(|(ms, sent)| knock(*ms) && *sent <= at)?;
			Some(*at - *sent)
		})
		.collect();
	delays.sort();
	let median = delays[delays.len() / 2];
	eprintln!(
		"{} blocks for the actuators, {} knocks after {median:?} ({:?} at most), {speaker} on the speaker, {heard} packets",
		arrivals.len(),
		haptics.len(),
		delays.last(),
	);
	assert!(arrivals.len() > 3500, "a block each millisecond: {}", arrivals.len());
	assert!((38..=82).contains(&haptics.len()), "{} knocks", haptics.len());
	assert!(speaker >= 38, "{speaker} knocks on the speaker");
	assert!(median < Duration::from_millis(12), "{median:?}");
	assert!(heard > 700, "the session's sound goes on: {heard}");

	// Its microphone, which only an application that chooses it records.
	let mut recorder = session
		.command("parecord")
		.args(["--raw", "--format=float32le", "--channels=2", "--latency-msec=10"])
		.arg(format!("--device=alsa_input.{CARD}.analog-stereo"))
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let mut recording = recorder.stdout.take().unwrap();
	let _recorder = Client(recorder);
	let reader = std::thread::spawn(move || {
		let mut samples = vec![0u8; 48_000 * 8];
		std::io::Read::read_exact(&mut recording, &mut samples).unwrap();
		samples
	});
	while !reader.is_finished() {
		sound.record(&[0.25; 480]);
		session.hear(SECOND / 200, |_| false);
	}
	let recorded = reader.join().unwrap();
	let present_samples = (recorded.as_chunks::<4>().0.iter())
		.filter(|sample| (f32::from_le_bytes(**sample) - 0.25).abs() < 0.01)
		.count();
	assert!(present_samples > 24_000, "{present_samples} of 96000 samples");

	// Another client with another layout: the card stays, and is never the default.
	session.reconnect(AudioChannels::Surround71, 10);
	session.wait_for_layout(AudioChannels::Surround71);
	assert!(present(&session));
	is_default(&session);
	assert!(session.audible(), "the music goes on");

	drop(card);
	let unplugged = Instant::now();
	while present(&session) {
		assert!(unplugged.elapsed() < PATIENCE, "the card goes");
		let _ = session.hear(SECOND / 50, |_| false);
	}
	// A card that outlives the sound server ends by itself.
	let card = PadCard::new(&session.sockets.pipewire, model, sound).unwrap();
	session.stop();
	let stopped = Instant::now();
	while !card.ended() {
		assert!(stopped.elapsed() < PATIENCE, "the card ends");
		std::thread::sleep(SECOND / 50);
	}
}

/// Applications that prefer native PipeWire (OpenAL Soft here, like SDL3) find
/// the session's output with the environment the application gets.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and openal-info: MOONSHINE_TEST_PIPEWIRE=1"]
fn openal_finds_the_sessions_output() {
	let session = Session::start(AudioChannels::Stereo, 5);
	let context = crate::session::application::ApplicationContext {
		seat_input: None,
		unit_name: "test.service".into(),
		audio: session.sockets.clone(),
		xdisplay: 0,
		wayland_display: "wayland-test".into(),
		hdr: false,
		extra_env: Default::default(),
		frame_limit: None,
		sandbox: Default::default(),
		session_name: "test".into(),
		device_name: "test".into(),
	};
	let environment = crate::session::application::make_envs(&context, &[], &Default::default()).unwrap();
	let output = Command::new("openal-info")
		.envs(environment.iter().filter_map(|entry| entry.split_once('=')))
		// No user configuration may choose the backend.
		.env("XDG_CONFIG_HOME", session.directory.path())
		.env_remove("ALSOFT_DRIVERS")
		.env("ALSOFT_LOGLEVEL", "3")
		.output()
		.expect("openal-info");
	let text = format!(
		"{}{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(output.status.success(), "{text}");
	assert!(text.contains("Initialized backend \"pipewire\""), "{text}");
	assert!(text.contains("Default playback device: Pyroshine\n"), "{text}");
	assert!(text.contains("** Info for device \"Pyroshine\" **"), "{text}");
	session.stop();
}

/// A stream at another rate keeps its tone, a killed client leaves the others
/// playing, and a short sound plays to its end.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and pacat: MOONSHINE_TEST_PIPEWIRE=1"]
fn clients_come_and_go() {
	let session = Session::start(AudioChannels::Stereo, 5);
	let map = "--channel-map=front-left,front-right";
	let (mut victim, _) = pacat(&session, &[map, "--rate=48000"], vec![0.0, 0.4], 48_000 * 60);
	let (mut other, _) = pacat(&session, &[map, "--rate=44100"], vec![0.4, 0.0], 44_100 * 60);
	let near = |peak: f32, level: f32| (peak - level).abs() < 0.02;
	assert!(
		session
			.hear(PATIENCE, |peaks| near(peaks[0], 0.4) && near(peaks[1], 0.4))
			.is_some()
	);
	victim.0.kill().unwrap();
	assert!(
		session
			.hear(PATIENCE, |peaks| near(peaks[0], 0.4) && near(peaks[1], 0.0))
			.is_some()
	);
	assert!(other.alive());
	drop(other);
	let (mut short, writer) = pacat(&session, &[map, "--rate=48000"], vec![0.4, 0.4], 100);
	writer.join().unwrap();
	let started = Instant::now();
	while short.alive() {
		assert!(
			started.elapsed() < PATIENCE,
			"the drain of a short sound is acknowledged"
		);
		std::thread::sleep(Duration::from_millis(10));
	}
	session.stop();
}

/// The signal-to-noise ratio of a tone of 1 kHz in one channel of `samples`.
fn snr_db(samples: &[f32]) -> f64 {
	let step = std::f64::consts::TAU * 1000.0 / f64::from(CAPTURE_SAMPLE_RATE);
	let wave = |n: usize| (n as f64 * step).sin_cos();
	let count = samples.len() as f64;
	let (mut sine, mut cosine) = (0.0, 0.0);
	for (n, sample) in samples.iter().enumerate() {
		let (s, c) = wave(n);
		sine += f64::from(*sample) * s * 2.0 / count;
		cosine += f64::from(*sample) * c * 2.0 / count;
	}
	let (mut signal, mut noise) = (0.0, 0.0);
	for (n, sample) in samples.iter().enumerate() {
		let (s, c) = wave(n);
		let tone = sine * s + cosine * c;
		signal += tone * tone;
		noise += (f64::from(*sample) - tone).powi(2);
	}
	10.0 * (signal / noise).log10()
}

/// Dialog of a 44.1 kHz stream once sounded robotic, at 21 dB.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and pacat: MOONSHINE_TEST_PIPEWIRE=1"]
fn a_stream_at_another_rate_keeps_its_quality() {
	let session = Session::start(AudioChannels::Stereo, 5);
	let mut child = session
		.command("pacat")
		.args([
			"--playback",
			"--raw",
			"--format=float32le",
			"--rate=44100",
			"--channels=2",
		])
		.stdin(Stdio::piped())
		.spawn()
		.unwrap();
	let mut input = child.stdin.take().unwrap();
	let _client = Client(child);
	std::thread::spawn(move || {
		for n in 0..44_100 * 5 {
			let sample = ((f64::from(n) * std::f64::consts::TAU * 1000.0 / 44_100.0).sin() / 2.0) as f32;
			if std::io::Write::write_all(&mut input, &[sample.to_le_bytes(); 2].concat()).is_err() {
				return;
			}
		}
	});
	assert!(session.audible());
	std::thread::sleep(SECOND / 2);
	while session.frames.try_recv().is_ok() {}
	let left: Vec<f32> = (0..100)
		.flat_map(|_| session.frames.recv_timeout(SECOND).unwrap().buf)
		.step_by(2)
		.collect();
	let snr = snr_db(&left);
	eprintln!("a 44.1 kHz tone: {snr:.1} dB");
	assert!(snr > 60.0, "{snr} dB");
	session.stop();
}

/// Silence keeps coming while nothing plays, also after WirePlumber suspended
/// the output (5 s), and nothing is made for the encoder while no client
/// listens.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and pw-play: MOONSHINE_TEST_PIPEWIRE=1"]
fn the_clock_runs_without_sound_and_stops_without_a_listener() {
	let session = Session::start(AudioChannels::Stereo, 10);
	let tone = session.directory.path().join("tone.wav");
	write_tone(&tone, 1);
	let play = || Client(session.command("pw-play").arg(&tone).spawn().unwrap());
	let mut client = play();
	assert!(session.audible());
	while client.alive() {
		let _ = session.hear(SECOND / 100, |_| true);
	}
	let idle = Instant::now();
	let mut frames = 0;
	while idle.elapsed() < Duration::from_secs(7) {
		let peaks = session.hear(SECOND, |_| true).unwrap();
		assert!(
			idle.elapsed() < SECOND / 2 || peaks == [0.0, 0.0],
			"{peaks:?} while idle"
		);
		frames += 1;
	}
	assert!((630..=705).contains(&frames), "{frames} packets of 10 ms in 7 s");
	let mut client = play();
	assert!(session.audible(), "heard after the output was suspended");
	assert_eq!(session.counters.take().audio_underruns, 0);

	session.demand.set(false);
	std::thread::sleep(SECOND / 10);
	while session.frames.try_recv().is_ok() {}
	assert!(
		session.frames.recv_timeout(SECOND / 5).is_err(),
		"no frame without a listener"
	);
	assert!(client.alive() || client.0.wait().unwrap().success());
	session.demand.set(true);
	assert!(session.hear(SECOND, |_| true).is_some());
	session.stop();
}

/// The output's volume is an application's to change, as Steam's slider does.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5, pacat and pactl: MOONSHINE_TEST_PIPEWIRE=1"]
fn the_output_has_a_volume() {
	let session = Session::start(AudioChannels::Stereo, 5);
	let (_client, _) = pacat(&session, &["--rate=48000"], vec![0.4, 0.4], 48_000 * 60);
	let near = |level: f32| move |peaks: &[f32]| peaks.iter().all(|peak| (peak - level).abs() < 0.01);
	assert!(session.hear(PATIENCE, near(0.4)).is_some());
	session.output("pactl", &["set-sink-volume", "@DEFAULT_SINK@", "-6dB"]);
	assert!(session.hear(PATIENCE, near(0.4 * 0.501)).is_some());
	session.output("pactl", &["set-sink-mute", "@DEFAULT_SINK@", "1"]);
	assert!(session.hear(PATIENCE, near(0.0)).is_some());
	session.stop();
}

/// Wine binds a game's stream to the output it chose (`PA_STREAM_DONT_MOVE`).
/// It must still play when a reconnect replaced that output.
#[test]
#[ignore = "needs pipewire and WirePlumber 0.5: MOONSHINE_TEST_PIPEWIRE=1"]
fn a_stream_bound_to_the_output_survives_a_new_layout() {
	use pulseaudio::protocol as pulse;
	let mut session = Session::start(AudioChannels::Stereo, 5);
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.enable_all()
		.build()
		.unwrap();
	let socket = std::os::unix::net::UnixStream::connect(&session.sockets.pulse).unwrap();
	let _stream = runtime.block_on(async {
		let client = pulseaudio::Client::new_unix(c"bound", socket, Some(vec![0; 256])).unwrap();
		let parameters = pulse::PlaybackStreamParams {
			sample_spec: pulse::SampleSpec {
				format: pulse::SampleFormat::Float32Le,
				channels: 2,
				sample_rate: 48_000,
			},
			channel_map: pulse::ChannelMap::stereo(),
			cvolume: Some(pulse::ChannelVolume::norm(2)),
			sink_name: Some(c"moonshine".to_owned()),
			flags: pulse::stream::StreamFlags {
				no_move: true,
				..Default::default()
			},
			..Default::default()
		};
		let source = |bytes: &mut [u8]| {
			for sample in bytes.as_chunks_mut::<4>().0 {
				*sample = 0.4f32.to_le_bytes();
			}
			bytes.len()
		};
		let stream = client
			.create_playback_stream(parameters, pulseaudio::AsPlaybackSource::as_playback_source(source))
			.await
			.unwrap();
		(client, stream)
	});
	assert!(session.audible());
	for channels in [AudioChannels::Surround71, AudioChannels::Stereo] {
		session.reconnect(channels, 5);
		assert!(session.audible(), "still heard in {channels}");
	}
	session.stop();
}

/// What plays keeps its output, and is folded into each client's layout; what
/// starts afterwards gets that layout.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and pacat: MOONSHINE_TEST_PIPEWIRE=1"]
fn an_older_streams_channels_keep_their_places() {
	const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
	let mut session = Session::start(AudioChannels::Surround51, 5);
	session.wait_for_layout(AudioChannels::Surround51);
	let map = format!("--channel-map={}", POSITIONS[..6].join(","));
	let levels = vec![0.1, 0.2, 0.0, 0.0, 0.3, 0.4];
	let (_movie, _) = pacat(&session, &[&map, "--rate=48000"], levels, 48_000 * 60);
	let hear = |session: &Session, expected: &[f32]| {
		let mut last = Vec::new();
		let heard = session.hear(PATIENCE, |peaks| {
			last = peaks.to_vec();
			peaks
				.iter()
				.zip(expected)
				.all(|(peak, level)| (peak - level).abs() < 0.01)
		});
		assert!(heard.is_some(), "{last:?} instead of {expected:?}");
	};
	hear(&session, &[0.1, 0.2, 0.0, 0.0, 0.3, 0.4]);
	session.wait_for_layout(AudioChannels::Stereo);
	session.hear(SECOND / 2, |_| false);
	let streams = session.output("pactl", &["list", "short", "sink-inputs"]);
	let sinks = session.output("pactl", &["list", "short", "sinks"]);
	let surround = sinks.lines().find(|sink| sink.contains("moonshine-51")).unwrap();
	let index = surround.split('\t').next();
	assert_eq!(streams.split('\t').nth(1), index, "{streams}{sinks}");
	hear(&session, &[0.1 + 0.3 * G, 0.2 + 0.4 * G]);
	let (_game, _) = pacat(&session, &["--rate=48000"], vec![0.2, 0.1], 48_000 * 60);
	hear(&session, &[0.3 + 0.3 * G, 0.3 + 0.4 * G]);
	session.wait_for_layout(AudioChannels::Surround71);
	session.hear(SECOND / 2, |_| false);
	hear(&session, &[0.3, 0.3, 0.0, 0.0, 0.3, 0.4, 0.0, 0.0]);
	session.wait_for_layout(AudioChannels::Surround51);
	hear(&session, &[0.3, 0.3, 0.0, 0.0, 0.3, 0.4]);
	session.stop();
}

/// WirePlumber is started again when it exits; PipeWire's end is the session's.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5 and pacat: MOONSHINE_TEST_PIPEWIRE=1"]
fn the_sound_outlives_wireplumber_but_not_pipewire() {
	let session = Session::start(AudioChannels::Stereo, 5);
	// This session's daemons, found by the private folder they run in.
	let daemon = |name: &str| {
		std::fs::read_dir("/proc")
			.unwrap()
			.flatten()
			.map(|entry| entry.path())
			.find(|process| {
				std::fs::read_link(process.join("cwd")).is_ok_and(|cwd| cwd == session.directory.path())
					&& std::fs::read_to_string(process.join("comm")).is_ok_and(|comm| comm.trim() == name)
			})
			.map(|process| process.file_name().unwrap().to_str().unwrap().parse::<i32>().unwrap())
	};
	// SAFETY: the process is this test's own daemon.
	let kill = |name: &str| unsafe { libc::kill(daemon(name).unwrap(), libc::SIGKILL) };
	let (_client, _) = pacat(&session, &["--rate=48000"], vec![0.4, 0.0], 48_000 * 60);
	assert!(session.hear(PATIENCE, |peaks| peaks[0] > 0.3).is_some());
	kill("wireplumber");
	assert!(
		session.hear(PATIENCE, |peaks| peaks[0] > 0.3).is_some(),
		"what plays goes on"
	);
	let (_second, _) = pacat(&session, &["--rate=48000"], vec![0.0, 0.4], 48_000 * 60);
	assert!(
		session
			.hear(PATIENCE, |peaks| peaks[0] > 0.3 && peaks[1] > 0.3)
			.is_some(),
		"new clients are heard again"
	);
	kill("pipewire");
	wait_stopped(&session.stop);
	assert!(daemon("wireplumber").is_none() && daemon("pipewire").is_none());
	let reason = session.stop.shutdown_reason();
	assert_eq!(reason, Some(SessionShutdownReason::AudioServerStopped));
}

/// A paused game (its processes frozen) holds up nobody, and is heard again
/// when it goes on.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5, pacat and pw-play: MOONSHINE_TEST_PIPEWIRE=1"]
fn a_frozen_application_stops_no_clock() {
	let session = Session::start(AudioChannels::Stereo, 5);
	let tone = session.directory.path().join("tone.wav");
	write_tone(&tone, 60);
	for player in ["pacat", "pw-play"] {
		let mut command = session.command(player);
		if player == "pacat" {
			command.args(["--playback", "--file-format=wav"]);
		}
		let client = Client(command.arg(&tone).spawn().unwrap());
		assert!(session.audible(), "{player} is heard");
		// SAFETY: both signals go to this test's own child.
		let signal = |signal| unsafe { libc::kill(client.0.id() as i32, signal) };
		signal(libc::SIGSTOP);
		let started = Instant::now();
		let mut frames = 0;
		while started.elapsed() < 3 * SECOND {
			session.hear(SECOND, |_| true).unwrap();
			frames += 1;
		}
		assert!(
			(540..=605).contains(&frames),
			"{player}: {frames} packets of 5 ms in 3 s"
		);
		signal(libc::SIGCONT);
		assert!(session.audible(), "{player} is heard again");
	}
	session.stop();
}

/// The client's microphone is recorded in the formats applications ask for,
/// while something plays or not, and across a reconnect; without a client's
/// microphone it is silent.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5, parecord and pw-record: MOONSHINE_TEST_PIPEWIRE=1"]
fn applications_record_the_microphone() {
	let mut session = Session::start(AudioChannels::Stereo, 5);
	// Record for a second, with 480 samples of voice each 10 ms.
	let record = |session: &Session, program: &str, rate: u32, channels: u32, voice: Option<f32>| {
		let mut command = session.command(program);
		if program == "parecord" {
			command.args(["--raw", "--format=s16le", "--latency-msec=20"]);
		} else {
			command.args(["--raw", "--format=s16", "--latency=20ms"]);
		}
		command.args([format!("--rate={rate}"), format!("--channels={channels}")]);
		if program == "pw-record" {
			command.arg("-");
		}
		let mut client = Client(command.stdout(Stdio::piped()).spawn().unwrap());
		let mut output = client.0.stdout.take().unwrap();
		let reader = std::thread::spawn(move || {
			let mut bytes = Vec::new();
			let _ = std::io::Read::read_to_end(&mut output, &mut bytes);
			bytes
		});
		let started = Instant::now();
		for n in 1..=130u32 {
			if let Some(level) = voice {
				session.feed.push(&[level; 480]);
			}
			while session.frames.try_recv().is_ok() {}
			std::thread::sleep((n * SECOND / 100).saturating_sub(started.elapsed()));
		}
		drop(client);
		let bytes = reader.join().unwrap();
		let samples: Vec<i16> = bytes
			.as_chunks::<2>()
			.0
			.iter()
			.map(|b| i16::from_le_bytes(*b))
			.collect();
		let seconds = samples.len() as f32 / (rate * channels) as f32;
		assert!(seconds > 0.7, "{program} recorded {seconds} s");
		samples
	};
	let voiced = |samples: &[i16]| {
		samples
			.iter()
			.filter(|sample| (i32::from(**sample) - 16_384).abs() < 500)
			.count() as f32
			/ samples.len() as f32
	};
	let (mut player, mut _writer) = (None, None);
	for playing in [false, true] {
		if playing {
			let (client, writer) = pacat(&session, &["--rate=48000"], vec![0.1, 0.1], 48_000 * 60);
			(player, _writer) = (Some(client), Some(writer));
		}
		for (program, rate, channels) in [
			("parecord", 16_000, 2),
			("parecord", 48_000, 1),
			("pw-record", 48_000, 1),
		] {
			let share = voiced(&record(&session, program, rate, channels, Some(0.5)));
			eprintln!(
				"{program} at {rate} Hz, playing {playing}: {:.0} % voice",
				share * 100.0
			);
			assert!(share > 0.8, "{program} at {rate} Hz: {share}");
		}
		session.reconnect(AudioChannels::Surround51, 10);
	}
	drop(player);
	// What nobody records passes: a later recording does not start with it.
	session.feed.push(&[0.5; 4800]);
	std::thread::sleep(SECOND / 5);
	let quiet = record(&session, "parecord", 48_000, 1, None);
	assert!(quiet.iter().all(|sample| *sample == 0), "silent without a microphone");
	session.stop();
}

/// The session's sound also plays on another sound server: here, another
/// session's, in place of the desktop's.
#[test]
#[ignore = "needs pipewire and WirePlumber 0.5: MOONSHINE_TEST_PIPEWIRE=1"]
fn the_pcs_speakers_play_the_session() {
	use crate::session::stream::audio::speakers::Speakers;
	let session = Session::start(AudioChannels::Stereo, 10);
	let speakers = Speakers::start(AudioChannels::Stereo, session.sockets.pulse.clone());
	let started = Instant::now();
	let heard = session.hear(PATIENCE, |peaks| {
		// One packet of sound for each packet of the other session's clock.
		let phase = started.elapsed().as_secs_f32();
		let packet: Vec<f32> = (0..960)
			.map(|n| ((phase + (n / 2) as f32 / 48_000.0) * 440.0 * TAU).sin() / 2.0)
			.collect();
		speakers.play(&packet);
		peaks[0] > 0.3
	});
	assert!(heard.is_some());
	session.stop();
}

/// A session that ends before its stream started leaves nothing running, also
/// when it ends while the daemons start.
#[test]
#[ignore = "needs pipewire and WirePlumber 0.5: MOONSHINE_TEST_PIPEWIRE=1"]
fn a_session_without_a_stream_stops_its_server() {
	assert!(std::env::var_os(ENABLED).is_some(), "set {ENABLED}=1");
	let running = |directory: &Path| {
		std::fs::read_dir("/proc")
			.unwrap()
			.flatten()
			.filter(|entry| std::fs::read_link(entry.path().join("cwd")).is_ok_and(|cwd| cwd == directory))
			.count()
	};
	let directory = tempfile::tempdir().unwrap();
	let stop = ShutdownManager::new();
	let server = SessionAudio::launch(directory.path(), AudioChannels::Stereo, None, stop.clone()).unwrap();
	assert_eq!(running(directory.path()), 2);
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	wait_stopped(&stop);
	assert_eq!(running(directory.path()), 0);
	assert!(server.sockets().pulse.starts_with(directory.path()));

	// Something else of the session keeps its shutdown from completing.
	let stop = ShutdownManager::new();
	let other = stop.delay_shutdown_token().unwrap();
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	let cancelled = SessionAudio::launch(directory.path(), AudioChannels::Stereo, None, stop.clone());
	assert!(matches!(cancelled, Err(AudioServerError::Stopped(_))), "cancelled");
	drop(other);
	wait_stopped(&stop);
	assert_eq!(running(directory.path()), 0);
}

/// Desktop Mode records another PipeWire's output, here a session's in place
/// of the desktop's, in the layout each client negotiates, and offers the
/// client's microphone there without making it the default.
#[test]
#[ignore = "needs pipewire, WirePlumber 0.5, pacat and pactl: MOONSHINE_TEST_PIPEWIRE=1"]
fn desktop_mode_records_another_pipewire() {
	use crate::session::stream::audio::desktop::DesktopAudio;
	let mut desktop = Session::start(AudioChannels::Stereo, 5);
	let (frame_tx, frames) = audio_frame_channel(3);
	let (recycle, frame_recycle_rx) = crossbeam_channel::bounded(3);
	let (commands, reconfigure_rx) = crossbeam_channel::unbounded();
	let stop = ShutdownManager::new();
	DesktopAudio {
		remote: Some(desktop.sockets.pipewire.to_string_lossy().into_owned()),
		capture: true,
		sink: Some("moonshine".into()),
		channels: AudioChannels::Stereo,
		packet_duration_ms: 5,
		generation: AuthorizationGeneration::new(1),
		frame_tx,
		frame_recycle_rx,
		reconfigure_rx,
		microphone: Some(MicrophoneFeed::default()),
	}
	.spawn(stop.clone())
	.unwrap();
	// The recording's side of the harness, in place of the session's own.
	let desktop_stop = std::mem::replace(&mut desktop.stop, stop);
	desktop.frames = frames;
	desktop.recycle = recycle;
	desktop.commands = commands;
	desktop.channels = AudioChannels::Stereo;
	let (_client, _) = pacat(&desktop, &["--rate=48000"], vec![0.4, 0.4], 48_000 * 60);
	assert!(desktop.audible());
	for (channels, packet_ms) in [
		(AudioChannels::Stereo, 5),
		(AudioChannels::Surround51, 10),
		(AudioChannels::Stereo, 5),
	] {
		desktop.reconnect(channels, packet_ms);
		assert!(desktop.audible(), "{channels} at {packet_ms} ms");
	}
	let sources = desktop.output("pactl", &["list", "short", "sources"]);
	assert!(sources.contains("pyroshine.microphone"), "{sources}");
	assert_eq!(desktop.output("pactl", &["get-default-source"]).trim(), "moonshine_mic");
	desktop_stop
		.trigger_shutdown(SessionShutdownReason::UserStopped)
		.unwrap();
	wait_stopped(&desktop_stop);
	desktop.stop();
}

/// WirePlumber sometimes missed devices that appeared while it started, so a
/// session in a few hundred had no sound.
#[test]
#[ignore = "needs pipewire and WirePlumber 0.5: MOONSHINE_TEST_PIPEWIRE=1"]
fn every_server_starts_on_a_busy_host() {
	assert!(std::env::var_os(ENABLED).is_some(), "set {ENABLED}=1");
	let threads: Vec<_> = (0..24)
		.map(|_| {
			std::thread::spawn(|| {
				for _ in 0..25 {
					let directory = tempfile::tempdir().unwrap();
					let stop = ShutdownManager::new();
					let feed = Some(MicrophoneFeed::default());
					let server = SessionAudio::launch(directory.path(), AudioChannels::Stereo, feed, stop.clone());
					assert!(server.is_ok(), "{:?}", server.err());
					stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
					wait_stopped(&stop);
				}
			})
		})
		.collect();
	for thread in threads {
		thread.join().unwrap();
	}
}
