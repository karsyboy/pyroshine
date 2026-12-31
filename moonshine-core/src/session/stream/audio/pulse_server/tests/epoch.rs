use crate::session::stream::audio::pulse_server::*;
use std::sync::Arc;
use std::time::Duration;
#[tokio::test]
async fn same_mode_duration_and_layout_resumes_retain_pulse_connection() {
	use std::io::Read;
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("native");
	let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
	let (frame_tx, frame_rx) = crate::session::stream::audio::audio_frame_channel(3);
	let frame_rx = Arc::new(frame_rx);
	let (_recycle_tx, recycle_rx) = crossbeam_channel::bounded(3);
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
	let mut client = std::os::unix::net::UnixStream::connect(&path).unwrap();
	client.set_nonblocking(true).unwrap();
	tokio::time::sleep(Duration::from_millis(30)).await;
	for (index, (channels, duration, changed)) in
		[(2, 5, false), (2, 10, true), (6, 10, true), (8, 5, true), (2, 5, true)]
			.into_iter()
			.enumerate()
	{
		let generation = index as u64 + 2;
		let (applied, waiting) = tokio::sync::oneshot::channel();
		commands
			.send(PulseReconfigure {
				generation: AuthorizationGeneration::new(generation),
				reconfigure_capture: changed,
				channels,
				packet_duration_ms: duration,
				applied,
			})
			.unwrap();
		tokio::time::timeout(Duration::from_secs(1), waiting)
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let error = client.read(&mut [0; 1]).unwrap_err();
		assert_eq!(
			error.kind(),
			std::io::ErrorKind::WouldBlock,
			"Pulse socket remains connected"
		);
		// The capture producer stamps its generation and negotiated frame size.
		let frame = tokio::task::spawn_blocking({
			let rx = Arc::clone(&frame_rx);
			move || {
				loop {
					let f = rx.recv_timeout(Duration::from_secs(1)).unwrap();
					if f.generation == AuthorizationGeneration::new(generation) {
						break f;
					}
				}
			}
		})
		.await
		.unwrap();
		assert_eq!(frame.buf.len(), 48 * duration as usize * channels as usize);
	}
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}

#[tokio::test]
async fn pulse_skips_encoder_frames_when_media_demand_is_off() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("native");
	let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
	let (frame_tx, frame_rx) = crate::session::stream::audio::audio_frame_channel(3);
	let frame_rx = Arc::new(frame_rx);
	let (_recycle_tx, recycle_rx) = crossbeam_channel::bounded(3);
	let (_commands, command_rx) = crossbeam_channel::unbounded();
	let stop = ShutdownManager::new();
	let demand = crate::session::stream::MediaDemand::new();
	demand.set(false);
	PulseServer::spawn(
		listener,
		PulseServerConfig {
			channels: 2,
			packet_duration_ms: 5,
			frame_tx,
			frame_recycle_rx: recycle_rx,
			reconfigure_rx: command_rx,
			generation: AuthorizationGeneration::new(1),
			demand: demand.clone(),
			microphone: None,
			counters: Default::default(),
		},
		stop.clone(),
	)
	.unwrap();
	// Several 5 ms ticks pass with demand off: nothing should be pushed to the encoder.
	let rx = Arc::clone(&frame_rx);
	let skipped = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_millis(35)))
		.await
		.unwrap();
	assert!(matches!(skipped, Err(crossbeam_channel::RecvTimeoutError::Timeout)));
	// Turning demand back on immediately resumes encoder frame delivery.
	demand.set(true);
	let frame = tokio::task::spawn_blocking(move || frame_rx.recv_timeout(Duration::from_secs(1)))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(frame.buf.len(), 48 * 5 * 2);
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}
