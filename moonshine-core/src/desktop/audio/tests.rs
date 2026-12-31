//! Routing against a sound server in this process.

use std::io::{BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pulse::{
	Command, CommandReply, CommandTag, ModuleInfo, ProtocolError, PulseError, SinkInfo, SinkInputInfo, TagStructRead,
	TagStructReader, TagStructWrite, TagStructWriter,
};

use super::*;

/// What the fake server has.
#[derive(Default)]
struct State {
	sinks: Vec<SinkInfo>,
	playback: Vec<SinkInputInfo>,
	modules: Vec<ModuleInfo>,
	default: CString,
	/// PulseAudio says which module made a sink; PipeWire may not.
	hides_modules: bool,
	/// Commands that it refuses.
	refuses: Vec<CommandTag>,
	/// How often the playback is still listed where it was, after a move.
	slow_moves: usize,
	/// The moves that are not made yet: a stream, its new sink and `slow_moves`.
	moving: Vec<(u32, u32, usize)>,
	/// Every command that changes something.
	orders: Vec<String>,
	connected: Option<UnixStream>,
	next_index: u32,
}

impl State {
	fn output(&mut self, name: &CStr) -> u32 {
		self.next_index += 1;
		self.sinks.push(SinkInfo {
			index: self.next_index,
			name: name.into(),
			..Default::default()
		});
		self.next_index
	}

	fn play(&mut self, sink: &CStr) -> u32 {
		self.next_index += 1;
		let mut playback = SinkInputInfo {
			index: self.next_index,
			client_index: Some(3),
			sink_index: self.sinks.iter().find(|s| s.name.as_c_str() == sink).unwrap().index,
			..Default::default()
		};
		playback.props.set_bytes(c"object.serial", b"77\0");
		self.playback.push(playback);
		self.next_index
	}

	/// The sink that a stream plays on.
	fn heard_on(&self, playback: u32) -> &str {
		let sink = self.playback.iter().find(|p| p.index == playback).unwrap().sink_index;
		let sink = self.sinks.iter().find(|s| s.index == sink).unwrap();
		sink.name.to_str().unwrap()
	}

	fn streaming_sinks(&self) -> usize {
		let owned = |sink: &&SinkInfo| sink.name.to_str().unwrap().starts_with("moonshine.desktop.");
		self.sinks.iter().filter(owned).count()
	}
}

struct ModuleIndex(u32);
impl CommandReply for ModuleIndex {}
impl TagStructRead for ModuleIndex {
	fn read(ts: &mut TagStructReader<'_>, _: u16) -> std::result::Result<Self, ProtocolError> {
		Ok(Self(ts.read_u32()?))
	}
}
impl TagStructWrite for ModuleIndex {
	fn write(&self, ts: &mut TagStructWriter<'_>, _: u16) -> std::result::Result<(), ProtocolError> {
		ts.write_u32(self.0)
	}
}

/// Serves one client after the other, until dropped.
struct FakeServer {
	state: Arc<Mutex<State>>,
	listener: UnixListener,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeServer {
	/// With the outputs `speakers`, which is the default, and `headset`.
	fn start(path: &Path) -> Self {
		let _ = std::fs::remove_file(path);
		let listener = UnixListener::bind(path).unwrap();
		let mut state = State::default();
		state.output(c"speakers");
		state.output(c"headset");
		state.default = c"speakers".into();
		let state = Arc::new(Mutex::new(state));
		let thread = std::thread::spawn({
			let (listener, state) = (listener.try_clone().unwrap(), state.clone());
			move || {
				while let Ok((client, _)) = listener.accept() {
					state.lock().unwrap().connected = Some(client.try_clone().unwrap());
					serve(client, &state);
				}
			}
		});
		Self {
			state,
			listener,
			thread: Some(thread),
		}
	}

	fn state(&self) -> std::sync::MutexGuard<'_, State> {
		self.state.lock().unwrap()
	}
}

impl Drop for FakeServer {
	fn drop(&mut self) {
		// Ends `accept`, and then the client that is being served.
		let _ = socket2::SockRef::from(&self.listener).shutdown(std::net::Shutdown::Both);
		let connected = self
			.state
			.lock()
			.unwrap_or_else(|error| error.into_inner())
			.connected
			.take();
		if let Some(client) = connected {
			let _ = client.shutdown(std::net::Shutdown::Both);
		}
		let served = self.thread.take().unwrap().join();
		if !std::thread::panicking() {
			served.unwrap();
		}
	}
}

fn serve(client: UnixStream, state: &Mutex<State>) {
	const VERSION: u16 = pulse::MAX_VERSION;
	let mut client = BufReader::new(client);
	let mut subscribed = false;
	while let Ok((sequence, command)) = pulse::read_command_message(&mut client, VERSION) {
		let mut state = state.lock().unwrap();
		let mut message = Vec::new();
		if subscribed {
			// Before each answer, which the client must not take for one.
			let event = pulse::SubscriptionEvent {
				event_facility: pulse::SubscriptionEventFacility::SinkInput,
				event_type: pulse::SubscriptionEventType::Changed,
				index: Some(1),
			};
			pulse::write_command_message(&mut message, u32::MAX, &Command::SubscribeEvent(event), VERSION).unwrap();
		}
		if state.refuses.contains(&command.tag()) {
			pulse::write_error(&mut message, sequence, &PulseError::NotSupported).unwrap();
		} else {
			subscribed |= matches!(command, Command::Subscribe(_));
			answer(&mut state, &mut message, sequence, command);
		}
		drop(state);
		if client.get_mut().write_all(&message).is_err() {
			return;
		}
	}
}

fn answer(state: &mut State, message: &mut Vec<u8>, sequence: u32, command: Command) {
	fn reply(message: &mut Vec<u8>, sequence: u32, reply: &impl CommandReply) {
		pulse::write_reply_message(message, sequence, reply, pulse::MAX_VERSION).unwrap();
	}
	match command {
		Command::Auth(auth) => {
			assert_eq!(auth.cookie.len(), 256, "PipeWire refuses any other length");
			let version = pulse::AuthReply {
				version: pulse::MAX_VERSION,
				..Default::default()
			};
			return reply(message, sequence, &version);
		},
		Command::SetClientName(_) => {
			return reply(message, sequence, &pulse::SetClientNameReply { client_id: 1 });
		},
		Command::GetSinkInfoList => return reply(message, sequence, &state.sinks),
		Command::GetSinkInputInfoList => {
			let State { playback, moving, .. } = state;
			moving.retain_mut(|(index, sink, lists)| {
				if let Some(left) = lists.checked_sub(1) {
					*lists = left;
					return true;
				}
				playback.iter_mut().find(|p| p.index == *index).unwrap().sink_index = *sink;
				false
			});
			return reply(message, sequence, &state.playback);
		},
		Command::GetModuleInfoList => return reply(message, sequence, &state.modules),
		Command::GetServerInfo => {
			let info = pulse::ServerInfo {
				default_sink_name: Some(state.default.clone()),
				..Default::default()
			};
			return reply(message, sequence, &info);
		},
		Command::LoadModule(module) => {
			state.next_index += 1;
			let index = state.next_index;
			let arguments = module.arguments.unwrap();
			state.orders.push(format!(
				"load {} {}",
				module.name.to_str().unwrap(),
				arguments.to_str().unwrap()
			));
			let name = arguments.to_str().unwrap().split(' ').next().unwrap();
			let sink = state.output(&CString::new(name.strip_prefix("sink_name=").unwrap()).unwrap());
			let shown = (!state.hides_modules).then_some(index);
			state
				.sinks
				.iter_mut()
				.find(|s| s.index == sink)
				.unwrap()
				.owner_module_index = shown;
			state.modules.push(ModuleInfo {
				index,
				name: module.name,
				argument: Some(arguments),
				..Default::default()
			});
			return reply(message, sequence, &ModuleIndex(index));
		},
		Command::Subscribe(mask) => {
			use pulse::SubscriptionMask as Mask;
			assert_eq!(mask, Mask::SINK | Mask::SINK_INPUT | Mask::SERVER);
		},
		Command::SetDefaultSink(name) => {
			state.orders.push(format!("default {}", name.to_str().unwrap()));
			state.default = name;
		},
		Command::MoveSinkInput(target) => {
			assert_eq!(target.device_index, None);
			let (index, name) = (target.index.unwrap(), target.device_name.unwrap());
			let sink = state.sinks.iter().find(|s| s.name == name).unwrap().index;
			if !state.playback.iter().any(|p| p.index == index) {
				return pulse::write_error(message, sequence, &PulseError::NoEntity).unwrap();
			}
			state.moving.push((index, sink, state.slow_moves));
			state.orders.push(format!("move {index} {}", name.to_str().unwrap()));
		},
		Command::UnloadModule(index) => {
			let module = state.modules.iter().position(|m| m.index == index).unwrap();
			let module = state.modules.remove(module);
			let arguments = module.argument.unwrap();
			let owns = |sink: &SinkInfo| {
				let name = format!("sink_name={}", sink.name.to_str().unwrap());
				arguments.to_str().unwrap().split(' ').any(|argument| argument == name)
			};
			state.sinks.retain(|sink| !owns(sink));
			state.orders.push(format!("unload {index}"));
		},
		other => panic!("not a command of the guard: {other:?}"),
	}
	pulse::write_ack_message(message, sequence).unwrap();
}

struct Test {
	_folder: tempfile::TempDir,
	path: PathBuf,
	server: FakeServer,
}

impl Test {
	fn new() -> Self {
		let folder = tempfile::tempdir().unwrap();
		let path = folder.path().join("native");
		let server = FakeServer::start(&path);
		Self {
			_folder: folder,
			path,
			server,
		}
	}

	fn connect(&self) -> Audio {
		Audio::connect_to(vec![Server::Socket(self.path.clone())]).unwrap()
	}
}

/// As the guard does it when a stream starts.
fn take_over(audio: &mut Audio) -> AudioSnapshot {
	let mut snapshot = audio.snapshot("lease").unwrap();
	audio.create(&snapshot).unwrap();
	audio.update_snapshot(&mut snapshot).unwrap();
	audio.route(&snapshot).unwrap();
	snapshot
}

const STREAMING: &str = "moonshine.desktop.lease";

#[test]
fn the_sound_moves_to_the_stream_and_back_to_where_it_was() {
	for hides_modules in [false, true] {
		let test = Test::new();
		let (music, call) = {
			let mut state = test.server.state();
			state.hides_modules = hides_modules;
			// Another program's sink of the same kind stays.
			state.modules.push(ModuleInfo {
				index: 900,
				name: NULL_SINK.into(),
				argument: Some(c"sink_name=moonshine.desktop.lease2".into()),
				..Default::default()
			});
			(state.play(c"speakers"), state.play(c"headset"))
		};
		let mut audio = test.connect();
		let mut snapshot = take_over(&mut audio);
		{
			let state = test.server.state();
			assert_eq!(state.default.to_str().unwrap(), STREAMING);
			assert_eq!([state.heard_on(music), state.heard_on(call)], [STREAMING; 2]);
			assert_eq!(
				state.orders[0],
				"load module-null-sink sink_name=moonshine.desktop.lease rate=48000 channels=8 \
				 channel_map=front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right \
				 sink_properties=device.description=Pyroshine-Desktop"
			);
		}
		assert!(!audio.changed().unwrap(), "its own changes are done");

		// New playback goes to the stream, too, and later to the output that was the default.
		let game = test.server.state().play(c"headset");
		let notice = test.server.state().play(c"moonshine.desktop.lease");
		assert!(audio.update_snapshot(&mut snapshot).unwrap());
		assert!(!audio.update_snapshot(&mut snapshot).unwrap());
		audio.route(&snapshot).unwrap();
		assert_eq!(test.server.state().heard_on(game), STREAMING);

		audio.restore(&snapshot).unwrap();
		let state = test.server.state();
		assert_eq!(state.default.as_c_str(), c"speakers");
		assert_eq!(state.heard_on(music), "speakers");
		assert_eq!(state.heard_on(call), "headset");
		assert_eq!(state.heard_on(game), "headset");
		assert_eq!(state.heard_on(notice), "speakers");
		assert_eq!(state.streaming_sinks(), 0);
		let left: Vec<u32> = state.modules.iter().map(|module| module.index).collect();
		assert_eq!(left, [900]);
	}
}

#[test]
fn an_event_asks_for_the_routing_to_be_checked() {
	let test = Test::new();
	let mut audio = test.connect();
	assert!(audio.changed().unwrap(), "at first");
	assert!(audio.take_changed().unwrap());
	assert!(!audio.changed().unwrap());
	audio.sinks().unwrap();
	assert!(audio.changed().unwrap(), "the event that came with the answer");
	assert!(audio.take_changed().unwrap());
	assert!(!audio.take_changed().unwrap());
}

/// The guard was killed: another one has the journal only, here of a version that used libpulse.
#[test]
fn a_new_guard_restores_from_the_journal() {
	let test = Test::new();
	let call = test.server.state().play(c"headset");
	let mut audio = test.connect();
	take_over(&mut audio);
	drop(audio);

	let journal = format!(
		r#"{{"sink":"{STREAMING}","default_sink":"speakers","routes":{{"{call}:Some(3):77:":{{"index":{call},"destination":"headset"}}}}}}"#
	);
	let snapshot: AudioSnapshot = serde_json::from_str(&journal).unwrap();
	test.connect().restore(&snapshot).unwrap();
	let state = test.server.state();
	assert_eq!(state.default.as_c_str(), c"speakers");
	assert_eq!(state.heard_on(call), "headset");
	assert_eq!(state.streaming_sinks(), 0);
}

#[test]
fn an_output_that_is_gone_is_replaced_by_another() {
	let test = Test::new();
	let music = test.server.state().play(c"speakers");
	let mut audio = test.connect();
	let snapshot = take_over(&mut audio);
	test.server
		.state()
		.sinks
		.retain(|sink| sink.name.as_c_str() != c"speakers");
	audio.restore(&snapshot).unwrap();
	assert_eq!(test.server.state().default.as_c_str(), c"headset");
	assert_eq!(test.server.state().heard_on(music), "headset");

	let snapshot = take_over(&mut audio);
	test.server
		.state()
		.sinks
		.retain(|sink| sink.name.as_c_str() != c"headset");
	assert_eq!(
		audio.restore(&snapshot).unwrap_err(),
		"No desktop audio output is available for recovery"
	);
}

/// Its sinks and modules are gone with it. The guard keeps running and must not need a restart.
#[test]
fn the_sound_is_restored_after_the_server_was_restarted() {
	let mut test = Test::new();
	let mut audio = test.connect();
	let snapshot = take_over(&mut audio);

	// The old one ends first, and the new one is there a moment later.
	let path = test.path.clone();
	drop(std::mem::replace(
		&mut test.server,
		FakeServer::start(&path.with_extension("unused")),
	));
	assert_eq!(audio.changed().unwrap_err(), "Desktop audio server disconnected");
	std::fs::remove_file(&path).unwrap();
	let restarted = std::thread::spawn(move || {
		std::thread::sleep(Duration::from_millis(200));
		let server = FakeServer::start(&path);
		// It remembers its default output by name.
		server.state().default = CString::new(STREAMING).unwrap();
		server
	});
	audio.restore(&snapshot).unwrap();
	let server = restarted.join().unwrap();
	assert_eq!(server.state().default.as_c_str(), c"speakers");
	assert!(!audio.sinks().unwrap().is_empty(), "connected again");
}

/// PipeWire answers a move first and makes it then.
#[test]
fn moves_may_take_a_moment() {
	let test = Test::new();
	let call = test.server.state().play(c"headset");
	test.server.state().slow_moves = 3;
	let mut audio = test.connect();
	let snapshot = take_over(&mut audio);
	assert_eq!(test.server.state().heard_on(call), STREAMING);
	audio.restore(&snapshot).unwrap();
	assert_eq!(test.server.state().heard_on(call), "headset");

	let snapshot = take_over(&mut audio);
	test.server.state().slow_moves = usize::MAX;
	assert_eq!(
		audio.restore(&snapshot).unwrap_err(),
		"Playback restoration is incomplete"
	);
	assert_eq!(
		test.server.state().streaming_sinks(),
		1,
		"it stays while something plays on it"
	);
}

#[test]
fn what_the_server_refuses_is_an_error() {
	let test = Test::new();
	let refuse = |command: &[CommandTag]| test.server.state().refuses = command.to_vec();
	let mut audio = test.connect();
	let snapshot = audio.snapshot("lease").unwrap();

	refuse(&[CommandTag::LoadModule]);
	assert_eq!(
		audio.create(&snapshot).unwrap_err(),
		"Audio server cannot create a streaming sink"
	);
	refuse(&[]);
	audio.create(&snapshot).unwrap();
	assert_eq!(
		audio.create(&snapshot).unwrap_err(),
		"Streaming audio sink already exists"
	);

	refuse(&[CommandTag::SetDefaultSink]);
	assert_eq!(
		audio.route(&snapshot).unwrap_err(),
		"Cannot set the desktop audio output"
	);
	test.server.state().play(c"speakers");
	refuse(&[CommandTag::MoveSinkInput]);
	assert_eq!(audio.route(&snapshot).unwrap_err(), "Cannot move desktop playback");
	refuse(&[]);
	audio.route(&snapshot).unwrap();
	refuse(&[CommandTag::UnloadModule]);
	assert_eq!(
		audio.restore(&snapshot).unwrap_err(),
		"Cannot remove the owned streaming sink"
	);
	refuse(&[]);
	audio.restore(&snapshot).unwrap();
	assert!(audio.route(&snapshot).is_err(), "Streaming audio sink disappeared");

	drop(audio);
	refuse(&[CommandTag::Subscribe]);
	let refused = Audio::connect_to(vec![Server::Socket(test.path.clone())]);
	assert!(
		refused
			.err()
			.unwrap()
			.ends_with("Audio server refused routing notifications")
	);
}

#[test]
fn playback_that_ended_does_not_have_to_move() {
	let test = Test::new();
	test.connect().move_stream(4711, "headset").unwrap();
}

#[test]
fn the_first_server_that_answers_is_used_and_none_on_the_network() {
	let test = Test::new();
	let missing = Server::Socket(test.path.with_extension("missing"));
	let server = Server::Socket(test.path.clone());
	Audio::connect_to(vec![missing.clone(), server.clone(), Server::Network]).unwrap();

	let remote = Audio::connect_to(vec![missing.clone(), Server::Network, server]);
	let error = remote.err().unwrap();
	assert!(error.contains("PULSE_SERVER") && error.contains("network"), "{error}");
	let error = Audio::connect_to(vec![missing]).err().unwrap();
	assert!(
		error.starts_with("Cannot reach the user's PulseAudio-compatible server (pipewire-pulse)"),
		"{error}"
	);
}
