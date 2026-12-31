//! Review 2026-10-05 STAB-006: a client's end of stream and a client that never
//! stops writing must not trap the server's single thread. Each case is judged
//! by whether the server still serves reconfiguration, capture ticks and stop.

use crate::session::stream::audio::AudioFrameReceiver;
use crate::session::stream::audio::pulse_server::client::MAX_HELD;
use crate::session::stream::audio::pulse_server::playback::write_request_message;
use crate::session::stream::audio::pulse_server::server_state::sink_channel_map_names;
use crate::session::stream::audio::pulse_server::*;
use bytes::BytesMut;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

struct Server {
	_dir: tempfile::TempDir,
	path: PathBuf,
	frames: Arc<AudioFrameReceiver>,
	_recycle: crossbeam_channel::Sender<AudioFrame>,
	commands: crossbeam_channel::Sender<PulseReconfigure>,
	stop: ShutdownManager<SessionShutdownReason>,
	generation: AuthorizationGeneration,
}

impl Server {
	fn spawn() -> Self {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("native");
		let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let (frame_tx, frames) = crate::session::stream::audio::audio_frame_channel(3);
		let (recycle, recycle_rx) = crossbeam_channel::bounded(3);
		let (commands, command_rx) = crossbeam_channel::unbounded();
		let stop = ShutdownManager::new();
		PulseServer::spawn(
			listener,
			PulseServerConfig {
				channels: 2,
				packet_duration_ms: 5,
				frame_tx,
				frame_recycle_rx: recycle_rx,
				reconfigure_rx: command_rx,
				generation: AuthorizationGeneration::new(1),
				demand: crate::session::stream::MediaDemand::new(),
				microphone: None,
				counters: Default::default(),
			},
			stop.clone(),
		)
		.unwrap();
		Self {
			_dir: dir,
			path,
			frames: Arc::new(frames),
			_recycle: recycle,
			commands,
			stop,
			generation: AuthorizationGeneration::new(1),
		}
	}

	/// The event loop still answers a reconfiguration and still produces
	/// capture frames for it.
	async fn responsive(&mut self) -> bool {
		self.generation.advance();
		let generation = self.generation;
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.commands
			.send(PulseReconfigure {
				generation,
				reconfigure_capture: false,
				channels: 2,
				packet_duration_ms: 5,
				applied,
			})
			.unwrap();
		if !matches!(
			tokio::time::timeout(Duration::from_secs(2), waiting).await,
			Ok(Ok(Ok(())))
		) {
			return false;
		}
		let frames = self.frames.clone();
		tokio::task::spawn_blocking(move || {
			let deadline = Instant::now() + Duration::from_secs(2);
			while let Some(left) = deadline.checked_duration_since(Instant::now()) {
				match frames.recv_timeout(left) {
					Ok(frame) if frame.generation == generation => return true,
					Ok(_) => {},
					Err(_) => return false,
				}
			}
			false
		})
		.await
		.unwrap()
	}

	async fn stop(self) -> bool {
		self.stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(2), self.stop.wait_shutdown_complete())
			.await
			.is_ok()
	}
}

fn command(seq: u32, command: &pulse::Command) -> Vec<u8> {
	let mut message = Vec::new();
	pulse::write_command_message(&mut message, seq, command, pulse::MAX_VERSION).unwrap();
	message
}

fn descriptor(length: u32, channel: u32) -> Vec<u8> {
	let mut bytes = [0u8; pulse::DESCRIPTOR_SIZE];
	pulse::encode_descriptor(
		&mut bytes,
		&pulse::Descriptor {
			length,
			channel,
			offset: 0,
			flags: pulse::DescriptorFlags::empty(),
		},
	);
	bytes.to_vec()
}

/// A client that disconnects with replies unread (the server then sees a
/// connection reset) is an ordinary disconnect, not a client error.
#[test]
fn connection_resets_end_the_stream() {
	for kind in [
		std::io::ErrorKind::ConnectionReset,
		std::io::ErrorKind::BrokenPipe,
		std::io::ErrorKind::ConnectionAborted,
	] {
		assert!(
			crate::session::stream::audio::pulse_server::client::ends_stream(&std::io::Error::from(kind)),
			"{kind:?}"
		);
	}
	assert!(!crate::session::stream::audio::pulse_server::client::ends_stream(
		&std::io::Error::from(std::io::ErrorKind::InvalidData)
	));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_vanishing_with_unread_replies_is_removed() {
	let mut server = Server::spawn();
	let mut client = UnixStream::connect(&server.path).unwrap();
	client
		.write_all(&command(1, &pulse::Command::GetServerInfo).repeat(64))
		.unwrap();
	assert!(server.responsive().await);
	drop(client);
	assert!(server.responsive().await, "the server keeps serving after the reset");
	assert!(server.stop().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_of_stream_in_any_receive_state_removes_the_client() {
	let complete = command(1, &pulse::Command::GetServerInfo);
	let cases: [(&str, Vec<u8>); 4] = [
		("empty", Vec::new()),
		("partial descriptor", descriptor(100, u32::MAX)[..5].to_vec()),
		("partial payload", [descriptor(100, u32::MAX), vec![0; 10]].concat()),
		("complete command", complete),
	];
	for (name, bytes) in cases {
		let mut server = Server::spawn();
		let mut client = UnixStream::connect(&server.path).unwrap();
		assert!(server.responsive().await, "{name}: fixture");
		client.write_all(&bytes).unwrap();
		client.shutdown(std::net::Shutdown::Write).unwrap();
		assert!(
			server.responsive().await,
			"review 2026-10-05 STAB-006: {name} followed by EOF stalled the PulseAudio server"
		);
		// A complete request before the EOF is still answered, then the
		// server closes its side.
		client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
		let mut reply = Vec::new();
		let closed = client.read_to_end(&mut reply).is_ok();
		assert!(closed, "{name}: the server closes a client that ended its stream");
		assert_eq!(
			!reply.is_empty(),
			name == "complete command",
			"{name}: {} reply bytes",
			reply.len()
		);
		assert!(server.stop().await, "{name}: stop");
	}
}

/// A client that keeps sending requests without reading the replies is
/// served in bounded slices: capture and reconfiguration keep running, and
/// the client is dropped once its unread replies exceed the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flooding_non_reading_client_cannot_starve_the_server() {
	let mut server = Server::spawn();
	let mut client = UnixStream::connect(&server.path).unwrap();
	let request = command(1, &pulse::Command::GetServerInfo);
	let batch = request.repeat(1024);
	let writer = std::thread::spawn(move || {
		let mut written = 0usize;
		while client.write_all(&batch).is_ok() {
			written += batch.len();
			if written > 1 << 30 {
				break;
			}
		}
		written
	});
	for _ in 0..3 {
		assert!(server.responsive().await, "the server kept serving while flooded");
	}
	assert!(server.stop().await);
	// The server dropped the client (or stopped): the writer ends.
	assert!(writer.join().unwrap() > 0);
}

/// The sequence number and kind of the next message. `None` once the server closed the connection.
fn answer(client: &mut UnixStream) -> Option<(u32, pulse::CommandTag)> {
	let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
	client.read_exact(&mut message).ok()?;
	let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
	message.resize(pulse::DESCRIPTOR_SIZE + desc.length as usize, 0);
	client.read_exact(&mut message[pulse::DESCRIPTOR_SIZE..]).ok()?;
	// Two tagged numbers.
	let word = |at: usize| u32::from_be_bytes(message[at + 1..at + 5].try_into().unwrap());
	let tag = word(pulse::DESCRIPTOR_SIZE);
	let kind = if tag == pulse::CommandTag::Error as u32 {
		pulse::CommandTag::Error
	} else {
		pulse::CommandTag::Reply
	};
	Some((word(pulse::DESCRIPTOR_SIZE + 5), kind))
}

/// Connections and streams have a price in descriptors and memory, which an application cannot raise without end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_and_streams_are_limited() {
	let mut server = Server::spawn();
	let path = server.path.clone();
	let connect = move || {
		let client = UnixStream::connect(&path).unwrap();
		client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		client
	};
	let ask = |client: &mut UnixStream, seq| {
		let _ = client.write_all(&command(seq, &pulse::Command::GetServerInfo));
		answer(client)
	};
	let mut clients: Vec<_> = (0..MAX_CLIENTS).map(|_| connect()).collect();
	for client in &mut clients {
		assert_eq!(ask(client, 7), Some((7, pulse::CommandTag::Reply)));
	}
	assert_eq!(ask(&mut connect(), 7), None, "one connection too many");
	assert!(server.responsive().await);

	let create = |seq| {
		command(
			seq,
			&pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
				sample_spec: pulse::SampleSpec {
					format: pulse::SampleFormat::Float32Le,
					sample_rate: 48_000,
					channels: 2,
				},
				channel_map: pulse::ChannelMap::stereo(),
				buffer_attr: pulse::stream::BufferAttr {
					max_length: u32::MAX,
					target_length: u32::MAX,
					pre_buffering: u32::MAX,
					minimum_request_length: u32::MAX,
					fragment_size: u32::MAX,
				},
				..Default::default()
			}),
		)
	};
	// They count together, whoever has them.
	let mut accepted = 0;
	for (seq, turn) in (0..300).zip([0, 1].into_iter().cycle()) {
		clients[turn].write_all(&create(seq)).unwrap();
		let (_, kind) = std::iter::from_fn(|| answer(&mut clients[turn]))
			.find(|(answered, _)| *answered == seq)
			.expect("an answer");
		accepted += usize::from(kind == pulse::CommandTag::Reply);
	}
	assert_eq!(accepted, 256);
	assert!(server.responsive().await);

	// Who leaves makes room.
	clients.remove(0);
	assert!(server.responsive().await);
	assert_eq!(ask(&mut connect(), 7), Some((7, pulse::CommandTag::Reply)));
	assert!(server.stop().await);
}

/// A client that comes while the process has no descriptor left is served once there is one, without another client
/// that wakes the listener. Runs in a process of its own: the limit is the whole process's.
#[test]
fn a_client_waits_for_a_free_descriptor() {
	const NAME: &str = "a_client_waits_for_a_free_descriptor";
	if std::env::var_os("MOONSHINE_TEST_ALONE").is_none() {
		let path = module_path!().split_once("::").unwrap().1;
		let alone = std::process::Command::new(std::env::current_exe().unwrap())
			.args(["--exact", &format!("{path}::{NAME}")])
			.env("MOONSHINE_TEST_ALONE", "1")
			.output()
			.unwrap();
		let output = String::from_utf8_lossy(&alone.stdout);
		assert!(alone.status.success() && output.contains("1 passed"), "{output}");
		return;
	}
	let server = Server::spawn();
	let connect = || {
		let client = UnixStream::connect(&server.path).unwrap();
		client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		client
	};
	let served = |client: &mut UnixStream| {
		client.write_all(&command(7, &pulse::Command::GetServerInfo)).unwrap();
		answer(client) == Some((7, pulse::CommandTag::Reply))
	};
	// Stays: a descriptor that the server gives back later would serve the next client.
	let mut first = connect();
	assert!(served(&mut first));

	let limit = libc::rlimit {
		rlim_cur: 100,
		rlim_max: 100,
	};
	// SAFETY: only reads `limit`.
	assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
	let mut taken: Vec<_> = std::iter::from_fn(|| std::fs::File::open("/dev/null").ok()).collect();
	// One for the client, none for the server.
	taken.pop();
	let mut client = connect();
	std::thread::sleep(Duration::from_millis(200));
	assert!(
		std::fs::File::open("/dev/null").is_err(),
		"the server has not accepted it"
	);
	drop(taken);
	assert!(served(&mut client) && served(&mut first));
}

/// All clients share the room for replies that nobody reads and for all that is kept, but each has some for itself.
#[test]
fn what_is_kept_for_all_clients_counts_together() {
	let (socket, _peer) = mio::net::UnixStream::pair().unwrap();
	let mut client = Client::new(0, socket);
	let others = |unread| Shares {
		streams: 0,
		unread,
		held: unread,
	};
	let keep = |held| Shares {
		held,
		..Default::default()
	};
	client.outgoing.resize(512 * 1024, 0);
	assert!(!client.is_stuck(others(usize::MAX / 2)), "a little is always allowed");
	client.outgoing.resize(8 * 1024 * 1024, 0);
	assert!(!client.is_stuck(others(0)));
	assert!(client.is_stuck(others(MAX_OUTGOING_BUFFER - 8 * 1024 * 1024 + 1)));
	client.outgoing.clear();
	client.incoming.resize(2 * 1024 * 1024, 0);
	assert!(!client.is_stuck(keep(MAX_HELD - 2 * 1024 * 1024)));
	assert!(
		client.is_stuck(keep(MAX_HELD)),
		"requests that are not complete count, too"
	);
	client.incoming.truncate(1024 * 1024);
	assert!(!client.is_stuck(keep(usize::MAX / 2)));
}

/// Many clients that each have a request under way are too much together, although none is by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_requests_of_all_clients_are_limited() {
	const REQUEST: usize = 4 * 1024 * 1024;
	let mut server = Server::spawn();
	let mut request = Vec::new();
	let descriptor = pulse::Descriptor {
		length: REQUEST as u32,
		channel: 0,
		offset: 0,
		flags: pulse::DescriptorFlags::empty(),
	};
	pulse::write_descriptor(&mut request, &descriptor).unwrap();
	request.resize(REQUEST, 0);
	let clients: Vec<_> = (0..MAX_HELD / REQUEST + 8)
		.map(|_| {
			let mut client = UnixStream::connect(&server.path).unwrap();
			client.set_write_timeout(Some(Duration::from_secs(20))).unwrap();
			let written = client.write_all(&request);
			(client, written.is_ok())
		})
		.collect();
	assert!(server.responsive().await);
	let mut left = 0;
	for (mut client, written) in clients {
		client.set_nonblocking(true).unwrap();
		let waits = client
			.read(&mut [0])
			.is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock);
		left += usize::from(written && waits);
	}
	assert_eq!(left, MAX_HELD / REQUEST);
	assert!(server.stop().await);
}

/// Section 9 B/E: clients send mutated command and playback streams in
/// arbitrary fragments and then close, half-close or stall at random. The
/// event loop keeps reconfiguring and capturing, a well-formed client is
/// still answered after every round, and shutdown completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutated_client_streams_cannot_stall_the_server() {
	let auth = command(
		0,
		&pulse::Command::Auth(pulse::AuthParams {
			version: pulse::MAX_VERSION,
			..Default::default()
		}),
	);
	let mut name = pulse::Props::new();
	name.set(pulse::Prop::ApplicationName, c"fuzz");
	let name = command(1, &pulse::Command::SetClientName(name));
	let create = command(
		2,
		&pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
			sample_spec: pulse::SampleSpec {
				format: pulse::SampleFormat::S16Le,
				sample_rate: 48_000,
				channels: 2,
			},
			channel_map: pulse::ChannelMap::stereo(),
			..Default::default()
		}),
	);
	let audio = [descriptor(960, 0), vec![0x40; 960]].concat();
	let info = command(3, &pulse::Command::GetServerInfo);
	let corpus = vec![
		[auth.clone(), name.clone(), info.clone()].concat(),
		[auth.clone(), name.clone(), create.clone(), audio.clone(), audio.clone()].concat(),
		[auth.clone(), create, audio.repeat(4), info.clone()].concat(),
		[descriptor(u32::MAX, u32::MAX), info.clone()].concat(),
	];
	let mut fuzz = crate::test_fuzz::Mutator::new("pulse-client");
	let mut server = Server::spawn();
	for round in 0..crate::test_fuzz::iterations(24) {
		let clients: Vec<_> = (0..4)
			.map(|_| {
				let input = fuzz.mutate(&corpus);
				let reads: Vec<Vec<u8>> = fuzz.chunks(&input).into_iter().map(<[u8]>::to_vec).collect();
				let ending = fuzz.below(3);
				let path = server.path.clone();
				tokio::task::spawn_blocking(move || {
					let mut client = UnixStream::connect(path).unwrap();
					client.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
					for read in reads {
						if client.write_all(&read).is_err() {
							return None;
						}
					}
					match ending {
						0 => None,
						1 => {
							let _ = client.shutdown(std::net::Shutdown::Write);
							None
						},
						// Stay connected, unread, through the next checks.
						_ => Some(client),
					}
				})
			})
			.collect();
		let mut stalled = Vec::new();
		for client in clients {
			stalled.extend(client.await.unwrap());
		}
		assert!(server.responsive().await, "round {round}: event loop stalled");
		let mut healthy = UnixStream::connect(&server.path).unwrap();
		healthy.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
		healthy.write_all(&[auth.clone(), info.clone()].concat()).unwrap();
		let mut reply = [0u8; pulse::DESCRIPTOR_SIZE];
		assert!(
			healthy.read_exact(&mut reply).is_ok(),
			"round {round}: a well-formed client was not answered"
		);
		drop(stalled);
	}
	assert!(server.stop().await, "shutdown with fuzzed clients");
}

/// A client that writes like Chromium (Steam's web helper, Big Picture's UI
/// sound) is audible again after every reconnect flush. libpulse writes
/// only while its credit (initial request + REQUESTs - writes) is positive,
/// and Chromium writes whole buffers, overshooting a request. The server
/// used to forget that credit when a flushed stream underflowed and
/// re-entered prebuffering: with 512-frame buffers it then asked for
/// `prebuf` bytes against a client still in debt, the client wrote one
/// buffer short of `prebuf`, and a prebuffering stream never requests
/// again. The stream stayed silent until the next reconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chromium_like_client_is_audible_after_every_resume() {
	use std::sync::atomic::{AtomicBool, Ordering};

	const BUFFER: usize = 512 * 2 * 4; // 512 frames, f32 stereo
	let mut server = Server::spawn();
	let mut client = UnixStream::connect(&server.path).unwrap();
	let auth = pulse::Command::Auth(pulse::AuthParams {
		version: pulse::MAX_VERSION,
		..Default::default()
	});
	let mut name = pulse::Props::new();
	name.set(pulse::Prop::ApplicationName, c"chromium-like");
	let create = pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
		sample_spec: pulse::SampleSpec {
			format: pulse::SampleFormat::Float32Le,
			sample_rate: 48_000,
			channels: 2,
		},
		channel_map: pulse::ChannelMap::stereo(),
		buffer_attr: pulse::stream::BufferAttr {
			max_length: u32::MAX,
			target_length: 3 * BUFFER as u32,
			pre_buffering: u32::MAX,
			minimum_request_length: BUFFER as u32 / 2,
			fragment_size: u32::MAX,
		},
		flags: pulse::stream::StreamFlags {
			start_corked: true,
			adjust_latency: true,
			..Default::default()
		},
		..Default::default()
	});
	client
		.write_all(
			&[
				command(0, &auth),
				command(1, &pulse::Command::SetClientName(name)),
				command(2, &create),
			]
			.concat(),
		)
		.unwrap();

	let stop = Arc::new(AtomicBool::new(false));
	let player = std::thread::spawn({
		let stop = stop.clone();
		move || {
			client.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
			let chunk = [descriptor(BUFFER as u32, 0), 0.5f32.to_le_bytes().repeat(BUFFER / 4)].concat();
			let mut credit = 0i64;
			let mut channel = None;
			while !stop.load(Ordering::Relaxed) {
				let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
				match client.read_exact(&mut message) {
					Ok(()) => {},
					Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
						continue;
					},
					Err(e) => panic!("client read: {e}"),
				}
				let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
				let start = message.len();
				message.resize(start + desc.length as usize, 0);
				client.set_read_timeout(None).unwrap();
				client.read_exact(&mut message[start..]).unwrap();
				client.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
				match pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap() {
					(2, pulse::Command::Reply) => {
						let (_, reply) = pulse::read_reply_message::<pulse::CreatePlaybackStreamReply>(
							&mut std::io::Cursor::new(&message),
							pulse::MAX_VERSION,
						)
						.unwrap();
						credit += i64::from(reply.requested_bytes);
						channel = Some(reply.channel);
						let uncork = pulse::Command::CorkPlaybackStream(pulse::CorkStreamParams {
							channel: reply.channel,
							cork: false,
						});
						client.write_all(&command(3, &uncork)).unwrap();
					},
					(_, pulse::Command::Request(request)) => credit += i64::from(request.length),
					_ => {},
				}
				// Chromium's write callback: whole buffers until the request is covered.
				if let Some(channel) = channel {
					assert_eq!(channel, 0, "the chunk descriptor addresses channel 0");
					while credit > 0 {
						client.write_all(&chunk).unwrap();
						credit -= BUFFER as i64;
					}
				}
			}
		}
	});

	let audible = |generation: AuthorizationGeneration, frames: Arc<AudioFrameReceiver>| {
		let deadline = Instant::now() + Duration::from_secs(1);
		while let Some(left) = deadline.checked_duration_since(Instant::now()) {
			match frames.recv_timeout(left) {
				Ok(frame) if frame.generation == generation && frame.buf.iter().any(|v| *v > 0.1) => return true,
				Ok(_) => {},
				Err(_) => return false,
			}
		}
		false
	};
	assert!(
		tokio::task::spawn_blocking({
			let frames = server.frames.clone();
			move || audible(AuthorizationGeneration::new(1), frames)
		})
		.await
		.unwrap(),
		"the client plays before any resume"
	);
	let mut silent = Vec::new();
	for cycle in 0..60u64 {
		// Vary the flush's phase against the client's write cycle.
		tokio::time::sleep(Duration::from_millis(cycle * 7 % 23)).await;
		server.generation.advance();
		let generation = server.generation;
		let (applied, waiting) = tokio::sync::oneshot::channel();
		server
			.commands
			.send(PulseReconfigure {
				generation,
				reconfigure_capture: false,
				channels: 2,
				packet_duration_ms: 5,
				applied,
			})
			.unwrap();
		waiting.await.unwrap().unwrap();
		let frames = server.frames.clone();
		if !tokio::task::spawn_blocking(move || audible(generation, frames))
			.await
			.unwrap()
		{
			silent.push(cycle);
		}
	}
	stop.store(true, Ordering::Relaxed);
	player.join().unwrap();
	assert!(silent.is_empty(), "silent after resumes {silent:?}");
	assert!(server.stop().await);
}

/// SDL writes a whole mix buffer or nothing. A prebuffer that is still short
/// by less than that must be asked for another full mix buffer, or the
/// device callback never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sdl_prebuffer_shortfall_is_refilled_to_a_mix_buffer() {
	const MIXLEN: usize = 4096;
	let server = Server::spawn();
	let path = server.path.clone();
	let client = tokio::task::spawn_blocking(move || {
		let mut client = UnixStream::connect(&path).unwrap();
		client.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
		let auth = pulse::Command::Auth(pulse::AuthParams {
			version: pulse::MAX_VERSION,
			..Default::default()
		});
		let mut name = pulse::Props::new();
		name.set(pulse::Prop::ApplicationName, c"sdl");
		let create = pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
			sample_spec: pulse::SampleSpec {
				format: pulse::SampleFormat::Float32Le,
				sample_rate: 48_000,
				channels: 2,
			},
			channel_map: pulse::ChannelMap::stereo(),
			buffer_attr: pulse::stream::BufferAttr {
				max_length: u32::MAX,
				target_length: (MIXLEN * 4) as u32,
				pre_buffering: u32::MAX,
				minimum_request_length: MIXLEN as u32,
				fragment_size: u32::MAX,
			},
			..Default::default()
		});
		client
			.write_all(
				&[
					command(0, &auth),
					command(1, &pulse::Command::SetClientName(name)),
					command(2, &create),
				]
				.concat(),
			)
			.unwrap();

		let reply = loop {
			let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
			client.read_exact(&mut message).expect("create reply");
			let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
			let start = message.len();
			message.resize(start + desc.length as usize, 0);
			client.read_exact(&mut message[start..]).unwrap();
			let (seq, _) =
				pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap();
			if seq == 2 {
				let (_, reply) = pulse::read_reply_message::<pulse::CreatePlaybackStreamReply>(
					&mut std::io::Cursor::new(&message),
					pulse::MAX_VERSION,
				)
				.unwrap();
				break reply;
			}
		};
		assert!(reply.requested_bytes as usize >= MIXLEN, "{reply:?}");
		let pre = reply.buffer_attr.pre_buffering as usize;
		let credit = reply.requested_bytes as usize;
		let leave = MIXLEN - 8;
		let write_len = credit - leave;
		assert!(
			write_len < pre,
			"credit {credit} pre {pre} would already start playback"
		);
		let payload = [
			descriptor(write_len as u32, reply.channel),
			0.5f32.to_le_bytes().repeat(write_len / 4),
		]
		.concat();
		client.write_all(&payload).unwrap();

		let mut credit = leave;
		let deadline = Instant::now() + Duration::from_secs(1);
		while credit < MIXLEN {
			assert!(Instant::now() < deadline, "no mix-sized request; credit {credit}");
			let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
			client.read_exact(&mut message).expect("a further request");
			let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
			let start = message.len();
			message.resize(start + desc.length as usize, 0);
			client.read_exact(&mut message[start..]).unwrap();
			let (_, command) =
				pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap();
			if let pulse::Command::Request(request) = command {
				credit += request.length as usize;
			}
		}
		credit
	});
	let credit = client.await.unwrap();
	assert!(credit >= MIXLEN);
	assert!(server.stop().await);
}

/// A client that shrinks its buffer to what it has already written hears it:
/// playback starts, and the client is told so once, after the reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_buffer_shrunk_while_it_fills_starts_playing() {
	use std::sync::atomic::{AtomicBool, Ordering};

	const WRITTEN: u32 = 3840;
	let server = Server::spawn();
	let stop = Arc::new(AtomicBool::new(false));
	let listener = std::thread::spawn({
		let (frames, stop) = (server.frames.clone(), stop.clone());
		move || {
			let mut heard = false;
			while !stop.load(Ordering::Relaxed) {
				if let Ok(frame) = frames.recv_timeout(Duration::from_millis(20)) {
					heard |= frame.buf.iter().any(|sample| *sample > 0.4);
				}
			}
			heard
		}
	});
	let path = server.path.clone();
	tokio::task::spawn_blocking(move || {
		let mut client = UnixStream::connect(&path).unwrap();
		client.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
		let auth = pulse::Command::Auth(pulse::AuthParams {
			version: pulse::MAX_VERSION,
			..Default::default()
		});
		let mut name = pulse::Props::new();
		name.set(pulse::Prop::ApplicationName, c"resize");
		let create = pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
			sample_spec: pulse::SampleSpec {
				format: pulse::SampleFormat::S16Le,
				sample_rate: 48_000,
				channels: 2,
			},
			channel_map: pulse::ChannelMap::stereo(),
			buffer_attr: pulse::stream::BufferAttr {
				max_length: u32::MAX,
				target_length: u32::MAX,
				pre_buffering: u32::MAX,
				minimum_request_length: u32::MAX,
				fragment_size: u32::MAX,
			},
			..Default::default()
		});
		let resize = pulse::Command::SetPlaybackStreamBufferAttr(pulse::SetPlaybackStreamBufferAttrParams {
			index: 0,
			buffer_attr: pulse::stream::BufferAttr {
				max_length: WRITTEN,
				target_length: WRITTEN,
				pre_buffering: WRITTEN,
				minimum_request_length: 960,
				fragment_size: u32::MAX,
			},
			adjust_latency: false,
			early_requests: false,
		});
		client
			.write_all(
				&[
					command(0, &auth),
					command(1, &pulse::Command::SetClientName(name)),
					command(2, &create),
					descriptor(WRITTEN, 0),
					0x4000i16.to_le_bytes().repeat(WRITTEN as usize / 2),
					command(3, &resize),
				]
				.concat(),
			)
			.unwrap();

		// What the client is told, until the short buffer has run dry.
		let mut events = Vec::new();
		let deadline = Instant::now() + Duration::from_secs(5);
		while !events.contains(&"underflow") {
			assert!(Instant::now() < deadline, "{events:?}");
			let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
			if let Err(error) = client.read_exact(&mut message) {
				panic!("the stream never played ({error}): {events:?}");
			}
			let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
			let start = message.len();
			message.resize(start + desc.length as usize, 0);
			client.read_exact(&mut message[start..]).unwrap();
			match pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap() {
				(3, _) => events.push("reply"),
				(_, pulse::Command::Started(0)) => events.push("started"),
				(_, pulse::Command::Underflow(_)) => events.push("underflow"),
				_ => {},
			}
		}
		assert_eq!(events, ["reply", "started", "underflow"]);
	})
	.await
	.unwrap();
	// The underflow is sent in the tick after the last audible frame was queued.
	tokio::time::sleep(Duration::from_millis(50)).await;
	stop.store(true, Ordering::Relaxed);
	assert!(listener.join().unwrap(), "the buffered audio was played");
	assert!(server.stop().await);
}

/// A drain is answered exactly once: at once when nothing is buffered, and
/// after a tail shorter than one capture tick (and than the prebuffer) has
/// played. The stream and its write credit survive the drain, and deleting
/// a stream with a drain pending answers that drain with an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drains_finish_short_tails_and_keep_the_stream() {
	use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

	let server = Server::spawn();
	let stop = Arc::new(AtomicBool::new(false));
	// Count capture frames that carry the test signal.
	let audible = Arc::new(AtomicU32::new(0));
	let listener = std::thread::spawn({
		let (frames, stop, audible) = (server.frames.clone(), stop.clone(), audible.clone());
		move || {
			while !stop.load(Ordering::Relaxed) {
				if let Ok(frame) = frames.recv_timeout(Duration::from_millis(20))
					&& frame.buf.iter().any(|v| *v > 0.4)
				{
					audible.fetch_add(1, Ordering::Relaxed);
				}
			}
		}
	});
	let path = server.path.clone();
	tokio::task::spawn_blocking({
		let audible = audible.clone();
		move || {
			let mut client = UnixStream::connect(&path).unwrap();
			client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
			let requests = std::cell::Cell::new(0u32);
			// The next command answering `seq`, skipping stream notifications.
			let answer = |client: &mut UnixStream| -> (u32, pulse::Command, Vec<u8>) {
				let deadline = Instant::now() + Duration::from_secs(2);
				loop {
					assert!(Instant::now() < deadline, "no answer within 2 s");
					let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
					client.read_exact(&mut message).expect("an answer within 2 s");
					let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
					let start = message.len();
					message.resize(start + desc.length as usize, 0);
					client.read_exact(&mut message[start..]).unwrap();
					let (seq, command) =
						pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap();
					match command {
						pulse::Command::Request(_) => requests.set(requests.get() + 1),
						pulse::Command::Started(_) | pulse::Command::Underflow(_) => {},
						command => return (seq, command, message),
					}
				}
			};
			let tail = |frames: usize| {
				[
					descriptor(frames as u32 * 8, 0),
					0.5f32.to_le_bytes().repeat(frames * 2),
				]
				.concat()
			};

			let plays_beyond = |before: u32| {
				let deadline = Instant::now() + Duration::from_secs(5);
				while audible.load(Ordering::Relaxed) <= before {
					if Instant::now() >= deadline {
						return false;
					}
					std::thread::sleep(Duration::from_millis(5));
				}
				true
			};

			let auth = pulse::Command::Auth(pulse::AuthParams {
				version: pulse::MAX_VERSION,
				..Default::default()
			});
			let mut name = pulse::Props::new();
			name.set(pulse::Prop::ApplicationName, c"drain");
			let create = pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
				sample_spec: pulse::SampleSpec {
					format: pulse::SampleFormat::Float32Le,
					sample_rate: 48_000,
					channels: 2,
				},
				channel_map: pulse::ChannelMap::stereo(),
				buffer_attr: pulse::stream::BufferAttr {
					max_length: u32::MAX,
					target_length: 48_000 * 8,
					// One second: the tails below never start playback by themselves.
					pre_buffering: 48_000 * 8,
					minimum_request_length: u32::MAX,
					fragment_size: u32::MAX,
				},
				..Default::default()
			});
			client
				.write_all(
					&[
						command(0, &auth),
						command(1, &pulse::Command::SetClientName(name)),
						command(2, &create),
					]
					.concat(),
				)
				.unwrap();
			let (seq, _, message) = loop {
				let answer = answer(&mut client);
				if answer.0 == 2 {
					break answer;
				}
			};
			assert_eq!(seq, 2);
			let (_, reply) = pulse::read_reply_message::<pulse::CreatePlaybackStreamReply>(
				&mut std::io::Cursor::new(&message),
				pulse::MAX_VERSION,
			)
			.unwrap();
			let channel = reply.channel;
			assert_eq!(channel, 0, "the tail descriptor addresses channel 0");

			// Nothing buffered: answered at once.
			client
				.write_all(&command(3, &pulse::Command::DrainPlaybackStream(channel)))
				.unwrap();
			assert!(matches!(answer(&mut client), (3, pulse::Command::Reply, _)));

			// 100 frames: less than one 5 ms tick and than the prebuffer.
			client
				.write_all(&[tail(100), command(4, &pulse::Command::DrainPlaybackStream(channel))].concat())
				.unwrap();
			assert!(matches!(answer(&mut client), (4, pulse::Command::Reply, _)));
			assert!(plays_beyond(0), "the tail was played");

			// The stream still exists and asks for audio again.
			let requested = requests.get();
			let latency = pulse::Command::GetPlaybackLatency(pulse::LatencyParams {
				channel,
				now: std::time::SystemTime::now(),
			});
			client.write_all(&command(5, &latency)).unwrap();
			assert!(matches!(answer(&mut client), (5, pulse::Command::Reply, _)));
			// The audio goes first: triggered while empty, the stream could
			// underrun before it arrives and then wait for a full prebuffer.
			let before = audible.load(Ordering::Relaxed);
			client
				.write_all(&[tail(4800), command(6, &pulse::Command::TriggerPlaybackStream(channel))].concat())
				.unwrap();
			assert!(matches!(answer(&mut client), (6, pulse::Command::Reply, _)));
			assert!(requests.get() > requested, "the drained stream requests audio");
			assert!(plays_beyond(before), "writes after a drain play");

			// A corked stream keeps its drain pending; deleting it answers the
			// drain with an error before the delete's acknowledgement.
			let cork = pulse::Command::CorkPlaybackStream(pulse::CorkStreamParams { channel, cork: true });
			client.write_all(&command(7, &cork)).unwrap();
			assert!(matches!(answer(&mut client), (7, pulse::Command::Reply, _)));
			client
				.write_all(
					&[
						tail(100),
						command(8, &pulse::Command::DrainPlaybackStream(channel)),
						command(9, &pulse::Command::DeletePlaybackStream(channel)),
					]
					.concat(),
				)
				.unwrap();
			assert!(matches!(
				answer(&mut client),
				(8, pulse::Command::Error(pulse::PulseError::NoEntity), _)
			));
			assert!(matches!(answer(&mut client), (9, pulse::Command::Reply, _)));
		}
	})
	.await
	.unwrap();
	stop.store(true, Ordering::Relaxed);
	listener.join().unwrap();
	assert!(server.stop().await);
}

/// Real libpulse clients (`pacat`) play stereo, 5.1 and 7.1 in the sink's
/// channel map into the server; every channel reaches the capture frames.
/// (libpulse's default 5.1 map is AIFF's, which has no LFE.) A second client is
/// killed mid-stream (its socket ends without any shutdown handshake) while
/// the first keeps playing, and the server stays responsive.
/// `MOONSHINE_TEST_PULSE_CLIENT=1 cargo test -p moonshine-core real_pulse_clients -- --ignored`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs pacat (libpulse): MOONSHINE_TEST_PULSE_CLIENT=1"]
async fn real_pulse_clients_play_every_layout_and_may_vanish() {
	use std::process::{Command, Stdio};
	assert!(
		std::env::var_os("MOONSHINE_TEST_PULSE_CLIENT").is_some(),
		"set MOONSHINE_TEST_PULSE_CLIENT=1"
	);
	for channels in [2u8, 6, 8, 12] {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("native");
		let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let (frame_tx, frames) = crate::session::stream::audio::audio_frame_channel(3);
		let frames = Arc::new(frames);
		let (_recycle, recycle_rx) = crossbeam_channel::bounded(3);
		let (_commands, command_rx) = crossbeam_channel::unbounded();
		let stop = ShutdownManager::new();
		PulseServer::spawn(
			listener,
			PulseServerConfig {
				channels,
				packet_duration_ms: 5,
				frame_tx,
				frame_recycle_rx: recycle_rx,
				reconfigure_rx: command_rx,
				generation: AuthorizationGeneration::new(1),
				demand: crate::session::stream::MediaDemand::new(),
				microphone: None,
				counters: Default::default(),
			},
			stop.clone(),
		)
		.unwrap();
		let pacat = |frames: usize| {
			let mut child = Command::new("pacat")
				.args([
					&format!("--server=unix:{}", path.display()),
					"--playback",
					"--raw",
					"--format=float32le",
					"--rate=48000",
					&format!("--channels={channels}"),
					&format!("--channel-map={}", sink_channel_map_names(channels)),
					"--latency-msec=20",
				])
				.stdin(Stdio::piped())
				.stderr(Stdio::null())
				.spawn()
				.expect("pacat");
			let mut stdin = child.stdin.take().unwrap();
			let writer = std::thread::spawn(move || {
				// A distinct level per channel, so a dropped channel shows.
				let frame: Vec<u8> = (0..channels)
					.flat_map(|channel| (0.1 + 0.1 * f32::from(channel)).to_le_bytes())
					.collect();
				let block = frame.repeat(480);
				for start in (0..frames).step_by(480) {
					let len = (frames - start).min(480) * frame.len();
					if std::io::Write::write_all(&mut stdin, &block[..len]).is_err() {
						break;
					}
				}
			});
			(child, writer)
		};
		let (mut player, player_writer) = pacat(3 * 48_000);
		let (mut victim, _victim_writer) = pacat(30 * 48_000);
		// Mixed output carries every channel of the playing client.
		let levels = tokio::task::spawn_blocking({
			let frames = Arc::clone(&frames);
			move || {
				let deadline = Instant::now() + Duration::from_secs(3);
				while Instant::now() < deadline {
					let frame = frames.recv_timeout(Duration::from_secs(1)).unwrap();
					let levels: Vec<f32> = (0..usize::from(channels))
						.map(|channel| {
							frame
								.buf
								.iter()
								.skip(channel)
								.step_by(usize::from(channels))
								.fold(0f32, |m, v| m.max(v.abs()))
						})
						.collect();
					if levels.iter().all(|level| *level > 0.05) {
						return Some(levels);
					}
				}
				None
			}
		})
		.await
		.unwrap();
		assert!(levels.is_some(), "{channels} channels: every channel reaches capture");
		// End one client abruptly while the other plays.
		victim.kill().unwrap();
		victim.wait().unwrap();
		let still_capturing = tokio::task::spawn_blocking({
			let frames = Arc::clone(&frames);
			move || (0..20).all(|_| frames.recv_timeout(Duration::from_secs(1)).is_ok())
		})
		.await
		.unwrap();
		assert!(
			still_capturing,
			"{channels} channels: capture continues after a client vanished"
		);
		player_writer.join().unwrap();
		let _ = player.wait();
		// pacat drains its stream at the end of its input and exits once the
		// drain is acknowledged, here for a tail shorter than one tick.
		let (mut short, short_writer) = pacat(100);
		short_writer.join().unwrap();
		let deadline = Instant::now() + Duration::from_secs(3);
		while short.try_wait().unwrap().is_none() {
			if Instant::now() > deadline {
				short.kill().unwrap();
				panic!("{channels} channels: pacat's drain was not acknowledged");
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(2), stop.wait_shutdown_complete())
			.await
			.expect("stop after real clients");
	}
}

/// Real libpulse clients see the microphone as the default source and
/// record it in the format they ask for (`parecord`, resampled to 16 kHz
/// stereo s16 and at 48 kHz mono float); without a client microphone the
/// source is silent.
/// `MOONSHINE_TEST_PULSE_CLIENT=1 cargo test -p moonshine-core real_pulse_clients_record -- --ignored`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs parecord and pactl (libpulse): MOONSHINE_TEST_PULSE_CLIENT=1"]
async fn real_pulse_clients_record_the_microphone() {
	use std::process::{Command, Stdio};
	assert!(
		std::env::var_os("MOONSHINE_TEST_PULSE_CLIENT").is_some(),
		"set MOONSHINE_TEST_PULSE_CLIENT=1"
	);
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("native");
	let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
	let (frame_tx, frames) = crate::session::stream::audio::audio_frame_channel(3);
	let (_recycle, recycle_rx) = crossbeam_channel::bounded(3);
	let (_commands, command_rx) = crossbeam_channel::unbounded();
	let stop = ShutdownManager::new();
	let feed = MicrophoneFeed::default();
	PulseServer::spawn(
		listener,
		PulseServerConfig {
			channels: 2,
			packet_duration_ms: 10,
			frame_tx,
			frame_recycle_rx: recycle_rx,
			reconfigure_rx: command_rx,
			generation: AuthorizationGeneration::new(1),
			demand: crate::session::stream::MediaDemand::new(),
			microphone: Some(feed.clone()),
			counters: Default::default(),
		},
		stop.clone(),
	)
	.unwrap();
	// The encoder side keeps the clock's frames flowing.
	let drain = std::thread::spawn(move || while frames.recv_timeout(Duration::from_secs(1)).is_ok() {});
	let server = format!("--server=unix:{}", path.display());

	let pactl = |args: &[&str]| {
		let output = Command::new("pactl").arg(&server).args(args).output().expect("pactl");
		assert!(
			output.status.success(),
			"pactl {args:?}: {}",
			String::from_utf8_lossy(&output.stderr)
		);
		String::from_utf8_lossy(&output.stdout).into_owned()
	};
	assert!(pactl(&["get-default-source"]).contains(record::SOURCE_NAME));
	assert!(pactl(&["list", "short", "sources"]).contains(record::SOURCE_NAME));

	// Records for `seconds` while `speak` decides whether the client sends.
	let record = |format: &str, rate: u32, channels: u8, speak: bool| {
		let mut child = Command::new("parecord")
			.args([
				server.as_str(),
				"--raw",
				&format!("--format={format}"),
				&format!("--rate={rate}"),
				&format!("--channels={channels}"),
				"--latency-msec=20",
			])
			.stdout(Stdio::piped())
			.stderr(Stdio::null())
			.spawn()
			.expect("parecord");
		let mut stdout = child.stdout.take().unwrap();
		let reader = std::thread::spawn(move || {
			let mut bytes = Vec::new();
			let _ = std::io::Read::read_to_end(&mut stdout, &mut bytes);
			bytes
		});
		let start = Instant::now();
		while start.elapsed() < Duration::from_secs(1) {
			if speak {
				feed.push(&[0.5; 480]);
			}
			std::thread::sleep(Duration::from_millis(10));
		}
		child.kill().unwrap();
		child.wait().unwrap();
		reader.join().unwrap()
	};

	let voice = record("s16le", 16000, 2, true);
	let samples: Vec<i16> = voice
		.as_chunks::<2>()
		.0
		.iter()
		.map(|b| i16::from_le_bytes(*b))
		.collect();
	assert!(
		samples.len() > 16000,
		"about a second of stereo 16 kHz: {} samples",
		samples.len()
	);
	let loud = samples.iter().filter(|s| (i32::from(**s) - 16384).abs() < 2000).count();
	assert!(
		loud > samples.len() / 2,
		"the microphone is heard: {loud} of {}",
		samples.len()
	);

	let float = record("float32le", 48000, 1, true);
	let samples: Vec<f32> = float
		.as_chunks::<4>()
		.0
		.iter()
		.map(|b| f32::from_le_bytes(*b))
		.collect();
	let heard = samples.iter().filter(|s| (**s - 0.5).abs() < 1e-3).count();
	assert!(
		heard > samples.len() / 2,
		"the microphone is heard at 48 kHz float: {heard} of {}",
		samples.len()
	);

	// Audio the client already sent still plays out (up to the feed's
	// bound) after it stops; a recorder that starts before then hears it.
	let start = Instant::now();
	while feed.queued() > 0 {
		assert!(start.elapsed() < Duration::from_secs(2), "the microphone queue drains");
		std::thread::sleep(Duration::from_millis(5));
	}
	let quiet = record("s16le", 48000, 1, false);
	let sounding: Vec<usize> = quiet
		.as_chunks::<2>()
		.0
		.iter()
		.enumerate()
		.filter(|(_, b)| i16::from_le_bytes(**b) != 0)
		.map(|(i, _)| i)
		.collect();
	assert!(
		!quiet.is_empty() && sounding.is_empty(),
		"silent without a client microphone: {} of {} samples sound, the first at {:?} and the last at {:?}",
		sounding.len(),
		quiet.len() / 2,
		sounding.first(),
		sounding.last()
	);

	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	tokio::time::timeout(Duration::from_secs(2), stop.wait_shutdown_complete())
		.await
		.expect("stop after recording");
	drain.join().unwrap();
}

/// Clients that prefer native PipeWire over PulseAudio (OpenAL Soft here,
/// like SDL3) ignore `PULSE_SERVER`: with it alone, `openal-info` picks the
/// user's PipeWire and its devices. With the application unit's environment
/// it falls back to PulseAudio and finds the stream's output.
/// `MOONSHINE_TEST_PULSE_CLIENT=1 cargo test -p moonshine-core pipewire_preferring -- --ignored`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs openal-info and the user's PipeWire: MOONSHINE_TEST_PULSE_CLIENT=1"]
async fn pipewire_preferring_clients_use_the_stream_server() {
	use std::process::Command;
	assert!(
		std::env::var_os("MOONSHINE_TEST_PULSE_CLIENT").is_some(),
		"set MOONSHINE_TEST_PULSE_CLIENT=1"
	);
	let server = Server::spawn();
	// The encoder side keeps the clock's frames flowing.
	let frames = server.frames.clone();
	let drain = std::thread::spawn(move || while frames.recv_timeout(Duration::from_secs(1)).is_ok() {});
	// No user OpenAL configuration may choose the backend.
	let config_home = tempfile::tempdir().unwrap();
	let openal_info = |envs: &[String]| {
		let mut command = Command::new("openal-info");
		command
			.env_remove("PULSE_SERVER")
			.env_remove("PULSE_RUNTIME_PATH")
			.env_remove("PIPEWIRE_REMOTE")
			.env_remove("ALSOFT_DRIVERS")
			.env("XDG_CONFIG_HOME", config_home.path())
			.env("ALSOFT_LOGLEVEL", "3");
		for entry in envs {
			let (key, value) = entry.split_once('=').unwrap();
			command.env(key, value);
		}
		let output = command.output().expect("openal-info");
		assert!(output.status.success(), "openal-info failed");
		format!(
			"{}{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		)
	};

	let pulse_only = openal_info(&[format!("PULSE_SERVER=unix:{}", server.path.display())]);
	assert!(
		pulse_only.contains("Initialized backend \"pipewire\""),
		"the user's PipeWire is reachable, so PULSE_SERVER alone is bypassed:\n{pulse_only}"
	);

	let context = crate::session::application::ApplicationContext {
		seat_input: None,
		unit_name: "test.service".into(),
		pulse_socket_path: server.path.clone(),
		runtime_folder: None,
		xdisplay: 0,
		wayland_display: "wayland-test".into(),
		hdr: false,
		extra_env: Default::default(),
		frame_limit: None,
		profiles: None,
		sandbox: Default::default(),
		session_name: "test".into(),
		device_name: "test".into(),
	};
	let envs = crate::session::application::make_envs(&context, &[], &Default::default()).unwrap();
	let unit = openal_info(&envs);
	assert!(
		unit.contains("Initialized backend \"pulse\"") && !unit.contains("Initialized backend \"pipewire\""),
		"the application unit's environment selects the stream server:\n{unit}"
	);
	assert!(
		unit.contains("Default playback device: Moonshine virtual output")
			&& unit.contains("** Info for device \"Moonshine virtual output\" **"),
		"the stream's output is the default and opens:\n{unit}"
	);

	assert!(server.stop().await, "stop after the clients");
	drain.join().unwrap();
}

#[test]
fn write_request_message_matches_reference() {
	for version in [16u16, 26, 30, pulse::MAX_VERSION] {
		for (channel, length) in [(0u32, 1920u32), (1, 3840), (7, 65536)] {
			let mut expected = BytesMut::new();
			pulse::write_command_message(
				&mut ClientWriter(&mut expected),
				u32::MAX,
				&pulse::Command::Request(pulse::Request { channel, length }),
				version,
			)
			.unwrap();
			let mut actual = BytesMut::new();
			write_request_message(&mut actual, channel, length, version).unwrap();
			assert_eq!(actual, expected, "version={version} channel={channel} length={length}");
		}
	}
}
