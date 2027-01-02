#[test]
fn video_bitrate_leaves_room_for_fec_audio_and_overhead() {
	// 20 Mb/s with 20% FEC and 512 kb/s audio: 16 Mb/s, then 15.488, then 14.988.
	assert_eq!(super::video_bitrate_within(20_000_000, 20, 512_000), 14_988_000);
	// FEC above 80% is not taken off.
	assert_eq!(super::video_bitrate_within(10_000_000, 90, 0), 9_500_000);
	// Low bitrates keep most of it: audio at most a fifth, overhead a tenth.
	assert_eq!(super::video_bitrate_within(1_000_000, 0, 512_000), 720_000);
	assert_eq!(super::video_bitrate_within(0, 20, 512_000), 0);
}

use super::config::VideoStreamConfig;
use super::context::VideoStreamContext;
use super::handle::VideoStreamHandle;
use super::stream::VideoStream;
use super::transport::PacketSender;
use super::transport::VideoPacketMessage;
use super::*;
use crate::session::AuthorizationReceiver;
use crate::session::authorization::MediaStream;
use crate::session::capture::CapturePacing;
use crate::session::capture::frame::HdrModeState;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::StartLatch;
use crate::session::lifecycle::WorkerGuard;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
use crate::session::stream::test_support::SocketId;
use crate::session::stream::video::format::BitDepth;
use crate::session::stream::video::format::ChromaFormat;
use crate::session::stream::video::format::ColorRange;
use crate::session::stream::video::format::NegotiatedVideoFormat;
use crate::session::stream::video::format::VideoCodec;
use crate::session::stream::video::transport::fec::{FecChoice, FecMode};
use crate::session::stream::video::transport::gso_socket;
use crate::session::stream::video::transport::gso_socket::FramePacing;
use crate::session::stream::video::transport::gso_socket::UdpGsoSocket;
use crate::session::stream::video::transport::link_budget;
use crate::session::stream::video::transport::packetizer;
use crate::session::stream::video::transport::shard_batch;
use crate::session::stream::video::transport::shard_batch::NetworkCredit;
use crate::session::stream::video::transport::shard_batch::ShardBatch;
use async_shutdown::ShutdownManager;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::watch;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_and_stop_interrupt_blocked_network_work_and_release_all_credits() {
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	use std::time::Duration;
	for pause in [false, true] {
		let mut socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		socket.force_no_gso_for_test();
		socket.faults.stall_after = Some(1);
		let server = socket.local_addr().unwrap();
		let stop = ShutdownManager::new();
		let (mut handle, _probe) = VideoStreamHandle::for_test();
		let (tx, rx) = mpsc::channel(16);
		handle.packet_tx = tx.clone();
		let (pause_tx, pause_rx) = watch::channel(0u64);
		handle.pause_tx = pause_tx;
		let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
		let demand = MediaDemand::new();
		PacketSender {
			packets: rx,
			pauses: pause_rx,
			socket,
			authorization: authorization_rx,
			generation: AuthorizationGeneration::new(1),
			demand: demand.clone(),
			stop: stop.clone(),
			pacing: None,
			measured_pace_bps: 0,
			loss_pace: Default::default(),
			fps: 120,
			log_stats: false,
			counters: Default::default(),
		}
		.spawn(handle.start.waiter(), worker(&stop));
		handle.trigger();
		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		client.send_to(b"PING", server).await.unwrap();
		eventually(|| demand.wanted()).await;
		let credits = Arc::new(AtomicUsize::new(3));
		let mut completions = Vec::new();
		for _ in 0..3 {
			let mut batch = shard_batch::ShardBuf::new(3, 64, 0).into_batch();
			batch.hold_until_release(shard_batch::NetworkCredit::new(credits.clone()));
			let (sent, completed) = std::sync::mpsc::sync_channel(1);
			batch.set_send_completion(sent);
			completions.push(completed);
			tx.send(VideoPacketMessage::Batch(batch)).await.unwrap();
		}
		// The first datagram was submitted; the second is permanently blocked.
		tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut [0; 64]))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(credits.load(Ordering::Relaxed), 3);
		if pause {
			tokio::time::timeout(Duration::from_secs(1), handle.pause_for_reconfigure())
				.await
				.unwrap()
				.unwrap();
			let (ready, waiting) = tokio::sync::oneshot::channel();
			tx.send(VideoPacketMessage::BeginEpoch {
				preserve_pause: false,
				generation: AuthorizationGeneration::new(1),
				context: VideoStreamContext {
					fps: 120,
					bitrate: 750_000_000,
					..Default::default()
				},
				ready,
			})
			.await
			.unwrap();
			waiting.await.unwrap();
		} else {
			let _ = stop.trigger_shutdown(SessionShutdownReason::VideoPacketHandlerStopped);
		}
		if pause {
			let _ = stop.trigger_shutdown(SessionShutdownReason::VideoPacketHandlerStopped);
		}
		tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
			.await
			.unwrap();
		assert_eq!(credits.load(Ordering::Relaxed), 0);
		let completion = completions[0].try_recv().unwrap();
		assert_eq!(completion.outcome.submitted_datagrams, 1);
		assert_eq!(
			completion.disposition,
			if pause {
				shard_batch::CompletionDisposition::Discarded
			} else {
				shard_batch::CompletionDisposition::Cancelled
			}
		);
		for c in &completions[1..] {
			assert_eq!(c.try_recv().unwrap().outcome.submitted_datagrams, 0);
		}
		assert!(
			tokio::time::timeout(Duration::from_millis(20), client.recv_from(&mut [0; 64]))
				.await
				.is_err()
		);
	}
}

/// A started packet handler with PyroWave pacing, its channel, and a client
/// socket that pinged it (so batches are deliverable).
async fn paced_sender(
	socket: UdpGsoSocket,
	stop: &ShutdownManager<SessionShutdownReason>,
	pacing: FramePacing,
) -> (
	mpsc::Sender<VideoPacketMessage>,
	VideoStreamHandle,
	tokio::net::UdpSocket,
) {
	let server = socket.local_addr().unwrap();
	let (mut handle, _probe) = VideoStreamHandle::for_test();
	let (tx, rx) = mpsc::channel(128);
	handle.packet_tx = tx.clone();
	let (pause_tx, pause_rx) = watch::channel(0u64);
	handle.pause_tx = pause_tx;
	let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
	PacketSender {
		packets: rx,
		pauses: pause_rx,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: MediaDemand::new(),
		stop: stop.clone(),
		pacing: Some(pacing),
		measured_pace_bps: 0,
		loss_pace: handle.loss_pace.clone(),
		fps: 120,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(handle.start.waiter(), worker(stop));
	handle.trigger();
	let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	client.send_to(b"PING", server).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	(tx, handle, client)
}

/// One PyroWave-shaped frame: `shards` datagrams whose first bytes name
/// the frame and shard, paced over `window` at `pacing`'s bitrate.
fn paced_frame(frame: u32, shards: usize, pacing: FramePacing, window: std::time::Duration) -> ShardBatch {
	let mut buffer = shard_batch::ShardBuf::new(shards, 256, 0);
	for shard in 0..shards {
		buffer.shard_mut(shard)[..4].copy_from_slice(&frame.to_be_bytes());
		buffer.shard_mut(shard)[4..8].copy_from_slice(&(shard as u32).to_be_bytes());
	}
	let mut batch = buffer.into_batch();
	let encoded = (u128::from(pacing.bitrate_bps) * window.as_nanos() / 8 / 1_000_000_000) as usize;
	batch.set_frame_metadata(frame, encoded, shards, 0, 1);
	batch.set_pacing_origin(std::time::Instant::now());
	batch
}

/// Frames that the client loses slow down the sends that follow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_frames_slow_down_the_sends_that_follow() {
	use std::time::{Duration, Instant};
	const SHARDS: usize = 1000;
	/// The shortest of eight sends: a busy machine makes some longer.
	async fn send_time(tx: &mpsc::Sender<VideoPacketMessage>, pacing: FramePacing, first: u32) -> Duration {
		let mut shortest = Duration::MAX;
		for frame in first..first + 8 {
			// As long at its bitrate as its data takes there.
			let mut batch = paced_frame(frame, SHARDS, pacing, Duration::from_micros(20_480));
			let (sent, done) = tokio::sync::oneshot::channel();
			batch.observe_completion(move |completion| {
				let _ = sent.send(completion.finished_at);
			});
			let started = Instant::now();
			tx.send(VideoPacketMessage::Batch(batch)).await.unwrap();
			shortest = shortest.min(done.await.unwrap().duration_since(started));
		}
		shortest
	}
	// H.264, HEVC and AV1, and PyroWave with its capture slot.
	for frame_interval in [Duration::ZERO, Duration::from_millis(100)] {
		let pacing = FramePacing {
			bitrate_bps: 100_000_000,
			frame_interval,
			receive_window: None,
			link_bps: 0,
			burst_bps: 400_000_000,
		};
		let stop = ShutdownManager::new();
		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let (tx, handle, _client) = paced_sender(socket, &stop, pacing).await;
		let before = send_time(&tx, pacing, 1).await;
		for frame_index in 6..=8 {
			handle.report_fec_status(super::transport::fec::FrameFecStatus {
				frame_index,
				total_data_packets: 100,
				received_data_packets: 40,
				missing_packets_before_highest: 60,
				highest_received_sequence_number: 99,
				..Default::default()
			});
		}
		let after = send_time(&tx, pacing, 9).await;
		// 284 KB at 150 Mb/s take 15 ms, and at 400 Mb/s 6 ms. PyroWave goes at nine tenths of
		// the 40% that arrived, which is 144 Mb/s.
		assert!(after >= Duration::from_millis(14), "{before:?} {after:?}");
		assert!(before < Duration::from_millis(14), "{before:?}");
		let _ = stop.trigger_shutdown(SessionShutdownReason::VideoPacketHandlerStopped);
	}
}

/// The PyroWave admission policy (`FrameCredits`, two credits) against the
/// real paced sender: the next frame is handed over while the previous one
/// is still being sent, a third is admitted only once the first has
/// completed, and frames are sent and completed in order. Each send stalls
/// for 150 ms after its first datagram, so the overlap does not depend on how
/// fast a loaded machine schedules the producer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pyrowave_credits_overlap_paced_sends_within_their_bound() {
	use std::sync::{Arc, Mutex};
	use std::time::{Duration, Instant};
	const FRAMES: u32 = 8;
	const SHARDS: usize = 24;
	let pacing = FramePacing {
		bitrate_bps: 100_000_000,
		frame_interval: Duration::from_millis(12),
		receive_window: None,
		link_bps: 0,
		burst_bps: 0,
	};
	let window = Duration::from_millis(5);
	let stop = ShutdownManager::new();
	let mut socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	socket.force_no_gso_for_test();
	socket.faults.stall_after = Some(1);
	socket.faults.stall_duration = Some(Duration::from_millis(150));
	let (tx, _handle, client) = paced_sender(socket, &stop, pacing).await;

	let receiver = tokio::spawn(async move {
		let mut order = Vec::new();
		let mut buffer = [0u8; 512];
		while order.len() < FRAMES as usize * SHARDS {
			let Ok(Ok((_, _))) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buffer)).await
			else {
				break;
			};
			order.push((
				u32::from_be_bytes(buffer[..4].try_into().unwrap()),
				u32::from_be_bytes(buffer[4..8].try_into().unwrap()),
			));
		}
		order
	});

	let credits = Arc::new(shard_batch::FrameCredits::new(2));
	let completions = Arc::new(Mutex::new(Vec::new()));
	let producer = {
		let credits = credits.clone();
		let completions = completions.clone();
		std::thread::spawn(move || {
			let mut handoffs = Vec::new();
			let mut most_outstanding = 0;
			for frame in 0..FRAMES {
				if !credits.available() {
					assert!(credits.wait_available(Duration::from_secs(2)), "a credit is released");
				}
				let (credit, outstanding) = credits.take();
				most_outstanding = most_outstanding.max(outstanding);
				let mut batch = paced_frame(frame, SHARDS, pacing, window);
				batch.hold_until_release(credit);
				let completions = completions.clone();
				batch.observe_completion(move |completion| {
					completions
						.lock()
						.unwrap()
						.push((frame, completion.finished_at, completion.disposition));
				});
				handoffs.push(Instant::now());
				tx.blocking_send(VideoPacketMessage::Batch(batch)).unwrap();
			}
			(handoffs, most_outstanding)
		})
	};
	let (handoffs, most_outstanding) = tokio::task::spawn_blocking(move || producer.join().unwrap())
		.await
		.unwrap();
	let order = receiver.await.unwrap();
	// The sender records a frame only after its last datagram, which the
	// receiver may already have.
	let recorded = async {
		while completions.lock().unwrap().len() < FRAMES as usize {
			tokio::time::sleep(Duration::from_millis(1)).await;
		}
	};
	let _ = tokio::time::timeout(Duration::from_secs(2), recorded).await;
	let completions = completions.lock().unwrap().clone();

	assert_eq!(most_outstanding, 2);
	assert_eq!(completions.len(), FRAMES as usize);
	for (index, (frame, _, disposition)) in completions.iter().enumerate() {
		assert_eq!(*frame, index as u32, "completion order");
		assert_eq!(*disposition, shard_batch::CompletionDisposition::Submitted);
	}
	// Every following frame was handed over while its predecessor was still
	// being sent: producing (encoding) overlapped transmission.
	for frame in 1..FRAMES as usize {
		assert!(handoffs[frame] < completions[frame - 1].1, "frame {frame} overlapped");
	}
	// No frame was admitted before the frame two ahead of it had completed.
	for frame in 2..FRAMES as usize {
		assert!(
			handoffs[frame] > completions[frame - 2].1,
			"frame {frame} within the bound"
		);
	}
	// Datagrams arrive frame by frame, shard by shard.
	assert_eq!(order.len(), FRAMES as usize * SHARDS);
	assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "datagram order");
	assert_eq!(credits.outstanding(), 0);
	let _ = stop.trigger_shutdown(SessionShutdownReason::VideoPacketHandlerStopped);
	tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
		.await
		.unwrap();
}

/// A stalled link holds the producer at the credit bound instead of
/// queueing frames, and a pause returns every credit: the sent prefix of
/// the interrupted frame is reported, the queued frame is discarded whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pyrowave_credits_bound_a_stalled_link_and_pause_returns_them() {
	use std::sync::Arc;
	use std::time::Duration;
	let pacing = FramePacing {
		bitrate_bps: 100_000_000,
		frame_interval: Duration::from_millis(12),
		receive_window: None,
		link_bps: 0,
		burst_bps: 0,
	};
	let stop = ShutdownManager::new();
	let mut socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	socket.force_no_gso_for_test();
	socket.faults.stall_after = Some(4);
	let (tx, handle, _client) = paced_sender(socket, &stop, pacing).await;

	let credits = Arc::new(shard_batch::FrameCredits::new(2));
	let (dispositions_tx, dispositions) = std::sync::mpsc::channel();
	let producer = {
		let credits = credits.clone();
		std::thread::spawn(move || {
			let mut admitted = 0;
			for frame in 0..4 {
				if !credits.available() && !credits.wait_available(Duration::from_millis(200)) {
					// The link is stalled: admission waits rather than queueing.
					break;
				}
				let (credit, outstanding) = credits.take();
				assert!(outstanding <= 2);
				let mut batch = paced_frame(frame, 8, pacing, Duration::from_millis(2));
				batch.hold_until_release(credit);
				let dispositions_tx = dispositions_tx.clone();
				batch.observe_completion(move |completion| {
					let _ =
						dispositions_tx.send((frame, completion.disposition, completion.outcome.submitted_datagrams));
				});
				tx.blocking_send(VideoPacketMessage::Batch(batch)).unwrap();
				admitted += 1;
			}
			admitted
		})
	};
	let admitted = tokio::task::spawn_blocking(move || producer.join().unwrap())
		.await
		.unwrap();
	assert_eq!(admitted, 2, "the stalled first frame and one queued behind it");
	assert_eq!(credits.outstanding(), 2);

	tokio::time::timeout(Duration::from_secs(1), handle.pause_for_reconfigure())
		.await
		.unwrap()
		.unwrap();
	let mut completed: Vec<_> = dispositions.try_iter().collect();
	completed.sort_by_key(|(frame, _, _)| *frame);
	assert_eq!(
		completed,
		vec![
			(0, shard_batch::CompletionDisposition::Discarded, 4),
			(1, shard_batch::CompletionDisposition::Discarded, 0),
		]
	);
	assert_eq!(credits.outstanding(), 0);
	assert!(credits.available());
	let _ = stop.trigger_shutdown(SessionShutdownReason::VideoPacketHandlerStopped);
	tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
		.await
		.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encoded_frames_reach_only_the_current_started_browser_generation() {
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::time::Duration;

	use crate::session::authorization::StreamAuthorization;
	use crate::session::browser::{BrowserEndpoint, BrowserLink, EncodedFrame, FrameReport};
	use crate::session::stream::video::FrameStats;

	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (_pause_tx, pause_rx) = watch::channel(0u64);
	let (endpoint, mut link) = BrowserEndpoint::new();
	let ip = "127.0.0.1".parse().unwrap();
	let browser = StreamAuthorization::new(AuthorizationGeneration::new(1), ip)
		.unwrap()
		.with_browser(Some(endpoint));
	let (authorization_tx, authorization_rx) = watch::channel(browser);
	let demand = MediaDemand::new();
	PacketSender {
		packets: rx,
		pauses: pause_rx,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: demand.clone(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	let credits = std::sync::Arc::new(AtomicUsize::new(0));
	let (stats_tx, mut stats) = tokio::sync::broadcast::channel(16);
	let frame = |number: u32| {
		credits.fetch_add(1, Ordering::AcqRel);
		EncodedFrame {
			data: vec![number as u8],
			key_frame: true,
			recovery: false,
			frame_number: number,
			captured_at: std::time::Instant::now(),
			_credit: Some(NetworkCredit::new(credits.clone())),
			report: Some(FrameReport::new(
				FrameStats {
					frame_number: number,
					..Default::default()
				},
				stats_tx.clone(),
				std::time::Instant::now(),
			)),
		}
	};
	let nothing_arrives = |link: &mut BrowserLink| {
		assert!(link.video.try_recv().is_err(), "a frame was delivered");
	};

	// Before StartB: dropped, not queued.
	let all_released = || credits.load(Ordering::Acquire) == 0;
	tx.send(VideoPacketMessage::Encoded(frame(1))).await.unwrap();
	eventually(all_released).await;
	nothing_arrives(&mut link);

	start.open();
	// The handler wants frames once it has seen StartB for the browser's generation.
	eventually(|| demand.wanted()).await;
	tx.send(VideoPacketMessage::Encoded(frame(2))).await.unwrap();
	let delivered = tokio::time::timeout(Duration::from_secs(1), link.video.recv())
		.await
		.unwrap()
		.unwrap();
	assert_eq!(delivered.frame_number, 2);
	drop(delivered);

	// A Moonlight /resume replaces the browser's generation: nothing more reaches it.
	authorization_tx.send_replace(StreamAuthorization::new(AuthorizationGeneration::new(2), ip).unwrap());
	tx.send(VideoPacketMessage::Encoded(frame(3))).await.unwrap();
	// Every frame's encoder credit comes back, delivered or dropped.
	eventually(all_released).await;
	nothing_arrives(&mut link);
	// A replaced browser generation wants no frames.
	eventually(|| !demand.wanted()).await;

	// And each was counted once. The browser's sender sent none of them.
	for number in 1..=3 {
		let stats = tokio::time::timeout(Duration::from_secs(1), stats.recv())
			.await
			.unwrap()
			.unwrap();
		assert_eq!((stats.frame_number, stats.packet_count), (number, 0));
	}
	assert!(stats.try_recv().is_err());
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_pause_notification_cannot_pause_the_following_epoch() {
	use std::time::Duration;
	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let server = socket.local_addr().unwrap();
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (pause_tx, pause_rx) = watch::channel(0u64);
	let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
	let demand = MediaDemand::new();
	PacketSender {
		packets: rx,
		pauses: pause_rx,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: demand.clone(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	start.open();
	for _ in 0..32 {
		// Queue both ordered barriers and the urgent notification at once.
		// Either notification or FIFO reception may win the select.
		let (paused, pause_ack) = tokio::sync::oneshot::channel();
		let (ready, epoch_ack) = tokio::sync::oneshot::channel();
		pause_tx.send_modify(|g| *g += 1);
		tx.send(VideoPacketMessage::Pause(paused)).await.unwrap();
		tx.send(VideoPacketMessage::BeginEpoch {
			preserve_pause: false,
			generation: AuthorizationGeneration::new(1),
			context: VideoStreamContext::default(),
			ready,
		})
		.await
		.unwrap();
		pause_ack.await.unwrap();
		epoch_ack.await.unwrap();
		// Any unread urgent notification is now ready to run. It must not
		// disable the newly acknowledged epoch.
		tokio::time::sleep(Duration::from_millis(1)).await;
		client.send_to(b"PING", server).await.unwrap();
		eventually(|| demand.wanted()).await;
		let mut fresh = shard_batch::ShardBuf::new(1, 64, 0);
		fresh.shard_mut(0).fill(0x11);
		tx.send(VideoPacketMessage::Batch(fresh.into_batch())).await.unwrap();
		let mut buf = [0; 64];
		let (len, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(&buf[..len], &[0x11; 64]);
	}
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_ping_cannot_deliver_old_batches_before_epoch_activation() {
	use std::time::Duration;
	use tokio::net::UdpSocket;
	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let server = socket.local_addr().unwrap();
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (pause_tx, pause_rx) = watch::channel(0u64);
	let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
	let demand = MediaDemand::new();
	PacketSender {
		packets: rx,
		pauses: pause_rx,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: demand.clone(),
		stop: stop.clone(),
		pacing: Some(FramePacing {
			bitrate_bps: 650_000_000,
			frame_interval: Duration::from_secs(1) / 120,
			receive_window: None,
			link_bps: 0,
			burst_bps: 0,
		}),
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 120,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	start.open();
	let mut buf = [0u8; 64];
	for codec in [VideoCodec::PyroWave, VideoCodec::Hevc, VideoCodec::PyroWave] {
		let (ready, waiting) = tokio::sync::oneshot::channel();
		pause_tx.send_modify(|g| *g += 1);
		tx.send(VideoPacketMessage::Pause(ready)).await.unwrap();
		waiting.await.unwrap();
		let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		client.send_to(b"PING", server).await.unwrap();
		// Let the endpoint discovery arrive while negotiation is paused.
		tokio::time::sleep(Duration::from_millis(10)).await;
		let (ready, waiting) = tokio::sync::oneshot::channel();
		pause_tx.send_modify(|g| *g += 1);
		tx.send(VideoPacketMessage::Pause(ready)).await.unwrap();
		waiting.await.unwrap(); // Duplicate disconnect/ANNOUNCE pauses retain the new PING.
		let mut old = shard_batch::ShardBuf::new(1, 64, 0);
		old.shard_mut(0).fill(0xee);
		let mut old = old.into_batch();
		let (sent, completed) = std::sync::mpsc::sync_channel(1);
		old.set_send_completion(sent);
		tx.send(VideoPacketMessage::Batch(old)).await.unwrap();
		let (ready, waiting) = tokio::sync::oneshot::channel();
		tx.send(VideoPacketMessage::BeginEpoch {
			preserve_pause: true,
			generation: AuthorizationGeneration::new(1),
			context: VideoStreamContext::default(),
			ready,
		})
		.await
		.unwrap();
		waiting.await.unwrap();
		let mut detached = shard_batch::ShardBuf::new(1, 64, 0);
		detached.shard_mut(0).fill(0xdd);
		tx.send(VideoPacketMessage::Batch(detached.into_batch())).await.unwrap();
		let (ready, waiting) = tokio::sync::oneshot::channel();
		tx.send(VideoPacketMessage::BeginEpoch {
			preserve_pause: false,
			generation: AuthorizationGeneration::new(1),
			context: VideoStreamContext {
				fps: 120,
				bitrate: 650_000_000,
				format: NegotiatedVideoFormat {
					codec,
					..Default::default()
				},
				..Default::default()
			},
			ready,
		})
		.await
		.unwrap();
		waiting.await.unwrap();
		// Dropped old PyroWave batches still release their synchronous producer.
		assert!(completed.try_recv().is_ok());
		eventually(|| demand.wanted()).await;
		let mut fresh = shard_batch::ShardBuf::new(1, 64, 0);
		fresh.shard_mut(0).fill(0x11);
		tx.send(VideoPacketMessage::Batch(fresh.into_batch())).await.unwrap();
		let (len, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(&buf[..len], &[0x11; 64]);
		assert!(
			tokio::time::timeout(Duration::from_millis(10), client.recv_from(&mut buf))
				.await
				.is_err()
		);
	}
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
}

fn worker(stop: &ShutdownManager<SessionShutdownReason>) -> WorkerGuard {
	WorkerGuard::register(stop, SessionShutdownReason::VideoPacketHandlerStopped).unwrap()
}

/// Spawn a packet handler on an ephemeral port and return its address
/// and the identity of the socket it owns.
async fn spawn_unstarted(
	stop: &ShutdownManager<SessionShutdownReason>,
	start: &StartLatch,
) -> (std::net::SocketAddr, SocketId, mpsc::Sender<VideoPacketMessage>) {
	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let address = socket.local_addr().unwrap();
	let id = SocketId::of(&socket);
	let (tx, rx) = mpsc::channel(16);
	let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
	PacketSender {
		packets: rx,
		pauses: watch::channel(0u64).1,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: MediaDemand::new(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(stop));
	(address, id, tx)
}

/// STAB-001: a stop before `StartB` completes only after the packet
/// handler released its socket, so the next session can bind the port.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_before_start_releases_the_socket_before_completion() {
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (_address, socket, _tx) = spawn_unstarted(&stop, &start).await;
	tokio::task::yield_now().await;
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(1), stop.wait_shutdown_complete())
		.await
		.unwrap();
	assert!(
		!socket.is_open(),
		"completed shutdown must imply the video port is free"
	);
	// A late StartB cannot resurrect the stopped handler.
	start.open();
}

/// STAB-001: the stop can also arrive before the spawned thread first runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_before_the_thread_runs_is_still_joined() {
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (_address, socket, _tx) = spawn_unstarted(&stop, &start).await;
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(1), stop.wait_shutdown_complete())
		.await
		.unwrap();
	assert!(!socket.is_open());
}

/// STAB-001: `StartB` before the handler polls its gate, and duplicate
/// `StartB`, both leave exactly one running handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_and_duplicate_start_signals_start_the_handler() {
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (address, socket, tx) = spawn_unstarted(&stop, &start).await;
	assert!(start.open());
	assert!(!start.open());
	let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	client.send_to(b"PING", address).await.unwrap();
	assert!(delivers(&tx, &client, 0x5a).await, "an early StartB must not be lost");
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(1), stop.wait_shutdown_complete())
		.await
		.unwrap();
	assert!(!socket.is_open());
}

fn io_for_test(frames: crate::session::capture::admission::CaptureReceiver) -> VideoStreamIo {
	VideoStreamIo {
		frames,
		hdr_metadata: watch::channel(HdrModeState::new(false)).0,
		stats: broadcast::channel(1).0,
		counters: Default::default(),
		stop_cause: Default::default(),
	}
}

/// A port still owned by another session makes stream construction fail
/// cleanly (the manager then tears the partial session down); it never
/// starts a stream on a different port.
#[tokio::test]
async fn busy_udp_port_fails_stream_construction() {
	let occupied = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let port = occupied.local_addr().unwrap().port();
	let (_capture_tx, capture_rx) = crate::session::capture::admission::capture_channel();
	let config = VideoStreamConfig {
		port,
		..Default::default()
	};
	assert!(
		VideoStream::new(config, EncoderTable::default(), "127.0.0.1", io_for_test(capture_rx),)
			.await
			.is_err()
	);
	let audio = crate::session::stream::audio::AudioStreamConfig {
		port,
		microphone: false,
		..Default::default()
	};
	assert!(
		crate::session::stream::audio::AudioStream::new(
			audio,
			"127.0.0.1".into(),
			crate::session::stream::audio::AudioSource::Pulse,
			None,
			ShutdownManager::new(),
		)
		.await
		.is_err()
	);
}

/// TEST-001 fault injection on the real owners: `VideoStream::start` spawns
/// the registered UDP packet handler and then fails to construct the
/// pipeline (no verified capture device). Over 100 sessions on one fixed
/// port, the failed start must still be joined by the session's completion
/// and must release the port for the next session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_pipeline_construction_releases_the_started_packet_handler() {
	use crate::session::stream::test_support::{
		construct_on_fixed_port, fixed_udp_port, udp_port_can_be_taken, udp_port_open_here,
	};
	let port = fixed_udp_port();
	let config = VideoStreamConfig {
		port,
		..Default::default()
	};
	let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
	for cycle in 0..100 {
		let stop = ShutdownManager::new();
		// Each attempt gets its own capture channel; keep the senders open.
		let mut capture_senders = Vec::new();
		let stream = construct_on_fixed_port(port, async || {
			let (capture_tx, capture_rx) = crate::session::capture::admission::capture_channel();
			capture_senders.push(capture_tx);
			VideoStream::new(
				config.clone(),
				EncoderTable::default(),
				"127.0.0.1",
				io_for_test(capture_rx),
			)
			.await
		})
		.await
		.unwrap_or_else(|e| panic!("cycle {cycle}: {e}"));
		assert!(cycle > 0 || !udp_port_can_be_taken(port));
		let keys = watch::channel(crate::session::keys::KeyLedger::default().publish(
			crate::session::SessionKeyData::new(
				crate::session::RemoteInputKey::from_bytes([1; 16]),
				crate::session::RemoteInputKeyId::new(1),
			),
		));
		let started = stream.start(
			VideoStreamContext {
				width: 1920,
				height: 1080,
				fps: 60,
				packet_size: 1392,
				bitrate: 20_000_000,
				..Default::default()
			},
			keys.1,
			AuthorizationGeneration::new(1),
			authorization_rx.clone(),
			stop.clone(),
		);
		assert!(started.is_err(), "cycle {cycle}: no capture device was verified");
		// The manager's failed-transition path stops the session.
		let _ = stop.trigger_shutdown(SessionShutdownReason::TransitionFailed);
		tokio::time::timeout(std::time::Duration::from_secs(5), stop.wait_shutdown_complete())
			.await
			.unwrap_or_else(|_| panic!("cycle {cycle}: started packet handler was not joined"));
		assert!(
			!udp_port_open_here(port),
			"cycle {cycle}: completed stop must release the port"
		);
	}
}

fn test_authorization(
	client: &str,
) -> (
	watch::Sender<crate::session::authorization::StreamAuthorization>,
	AuthorizationReceiver,
) {
	watch::channel(
		crate::session::authorization::StreamAuthorization::new(
			AuthorizationGeneration::new(1),
			client.parse().unwrap(),
		)
		.unwrap(),
	)
}

fn session_ping(authorization: &crate::session::authorization::StreamAuthorization, counter: u32) -> Vec<u8> {
	let mut ping = authorization.ping_payload(MediaStream::Video).as_bytes().to_vec();
	ping.extend(counter.to_be_bytes());
	ping
}

async fn send_frame(tx: &mpsc::Sender<VideoPacketMessage>, byte: u8) {
	let mut shard = shard_batch::ShardBuf::new(1, 64, 0);
	shard.shard_mut(0).fill(byte);
	tx.send(VideoPacketMessage::Batch(shard.into_batch())).await.unwrap();
}

/// Whether a frame of this byte arrives, perhaps after others.
async fn receives(socket: &tokio::net::UdpSocket, byte: u8) -> bool {
	let mut buf = [0u8; 128];
	let arrives = async {
		loop {
			let (len, _) = socket.recv_from(&mut buf).await.unwrap();
			if buf[..len] == [byte; 64] {
				break;
			}
		}
	};
	tokio::time::timeout(std::time::Duration::from_millis(200), arrives)
		.await
		.is_ok()
}

/// Send frames of this byte until one arrives. The sender has a thread of its own, which may
/// take a frame before the PING that names the client's endpoint, and then drops it.
async fn delivers(tx: &mpsc::Sender<VideoPacketMessage>, client: &tokio::net::UdpSocket, byte: u8) -> bool {
	for _ in 0..50 {
		send_frame(tx, byte).await;
		if receives(client, byte).await {
			return true;
		}
	}
	false
}

/// Wait until the sender's thread has done what makes `condition` true.
async fn eventually(condition: impl Fn() -> bool) {
	let waiting = async {
		while !condition() {
			tokio::time::sleep(std::time::Duration::from_millis(1)).await;
		}
	};
	tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
		.await
		.expect("the sender's thread gets there");
}

/// Unauthorized hosts, forged/stale payloads and legacy PINGs from session-ID
/// clients cannot redirect video; the authorized client may change ports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_discovery_is_bound_to_the_authorized_generation() {
	use tokio::net::UdpSocket;
	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let server = socket.local_addr().unwrap();
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (authorization_tx, authorization_rx) = test_authorization("127.0.0.1");
	authorization_tx.send_modify(crate::session::authorization::StreamAuthorization::require_session_id);
	PacketSender {
		packets: rx,
		pauses: watch::channel(0u64).1,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: MediaDemand::new(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	start.open();
	let current = authorization_tx.borrow().clone();

	// Another host knowing the payload, and the client with a wrong payload or
	// a legacy PING after announcing session-ID support.
	let attacker = UdpSocket::bind("127.0.0.2:0").await.unwrap();
	attacker.send_to(&session_ping(&current, 1), server).await.unwrap();
	let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let mut forged = session_ping(&current, 1);
	forged[3] ^= 0x20;
	client.send_to(&forged, server).await.unwrap();
	client.send_to(b"PING", server).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	send_frame(&tx, 0x11).await;
	assert!(!receives(&attacker, 0x11).await);
	assert!(!receives(&client, 0x11).await);

	// The authorized client discovers the endpoint, then moves to a new port.
	client.send_to(&session_ping(&current, 2), server).await.unwrap();
	assert!(delivers(&tx, &client, 0x22).await);
	let rebound = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	rebound.send_to(&session_ping(&current, 3), server).await.unwrap();
	assert!(delivers(&tx, &rebound, 0x33).await);
	// Of the frames before, the old port may have had some.
	assert!(delivers(&tx, &rebound, 0x34).await);
	assert!(!receives(&client, 0x34).await);
	// An attacker cannot steal it back.
	attacker.send_to(&session_ping(&current, 4), server).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	assert!(delivers(&tx, &rebound, 0x44).await);
	assert!(!receives(&attacker, 0x44).await);

	// A client that proved another address gets nothing at the old one from then
	// on, and frames at the new one with its first PING there.
	use crate::session::stream::encryption::EncryptionPolicy;
	authorization_tx.send_modify(|authorization| authorization.record_media_encryption(true));
	let mover = crate::session::authorization::ClientMover::new(&authorization_tx);
	assert!(mover.move_client(
		AuthorizationGeneration::new(1),
		"127.0.0.3".parse().unwrap(),
		EncryptionPolicy::new(0, 0)
	));
	send_frame(&tx, 0x45).await;
	assert!(!receives(&rebound, 0x45).await);
	let moved = UdpSocket::bind("127.0.0.3:0").await.unwrap();
	moved.send_to(&session_ping(&current, 5), server).await.unwrap();
	rebound.send_to(&session_ping(&current, 6), server).await.unwrap();
	assert!(delivers(&tx, &moved, 0x46).await);
	assert!(!receives(&rebound, 0x46).await);

	// After a resume, the previous generation's payload is stale, and
	// nothing reaches either endpoint until the new generation discovers its
	// endpoint and its epoch is activated (see
	// `authorization_replacement_stops_old_endpoint_delivery`).
	let next = crate::session::authorization::StreamAuthorization::new(
		AuthorizationGeneration::new(2),
		"127.0.0.1".parse().unwrap(),
	)
	.unwrap();
	authorization_tx.send_replace(next.clone());
	client.send_to(&session_ping(&current, 5), server).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	send_frame(&tx, 0x55).await;
	assert!(!receives(&client, 0x55).await);
	assert!(!receives(&rebound, 0x55).await);
	client.send_to(&session_ping(&next, 1), server).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	let (ready, activated) = tokio::sync::oneshot::channel();
	tx.send(VideoPacketMessage::BeginEpoch {
		preserve_pause: false,
		context: VideoStreamContext::default(),
		generation: next.generation(),
		ready,
	})
	.await
	.unwrap();
	activated.await.unwrap();
	assert!(delivers(&tx, &client, 0x66).await);
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
}

/// Review 2026-10-05 SEC-001: admitting a discovery PING is not authority
/// to keep transmitting. Once the grant is replaced (an HTTP `/resume`,
/// before any ANNOUNCE pause), batches admitted afterwards must not reach
/// the old generation's endpoint, and a PING of the new generation alone
/// must not resume delivery before an ordered epoch activation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authorization_replacement_stops_old_endpoint_delivery() {
	use tokio::net::UdpSocket;
	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let server = socket.local_addr().unwrap();
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (authorization_tx, authorization_rx) = test_authorization("127.0.0.1");
	authorization_tx.send_modify(crate::session::authorization::StreamAuthorization::require_session_id);
	PacketSender {
		packets: rx,
		pauses: watch::channel(0u64).1,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: MediaDemand::new(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	start.open();
	let old = authorization_tx.borrow().clone();
	let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	client.send_to(&session_ping(&old, 1), server).await.unwrap();
	assert!(
		delivers(&tx, &client, 0x11).await,
		"fixture: the current generation receives video"
	);

	let mut next = crate::session::authorization::StreamAuthorization::new(
		AuthorizationGeneration::new(2),
		"127.0.0.1".parse().unwrap(),
	)
	.unwrap();
	next.require_session_id();
	authorization_tx.send_replace(next.clone());
	send_frame(&tx, 0x22).await;
	assert!(
		!receives(&client, 0x22).await,
		"review 2026-10-05 SEC-001: the replaced generation's endpoint received a batch admitted after the grant changed"
	);

	// The new client (same host, new port) discovers the endpoint; that
	// alone must not activate media for the new generation.
	let resumed = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	resumed.send_to(&session_ping(&next, 1), server).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	send_frame(&tx, 0x33).await;
	assert!(
		!receives(&resumed, 0x33).await,
		"review 2026-10-05 SEC-001: a new-generation PING resumed delivery before epoch activation"
	);
	assert!(!receives(&client, 0x33).await);

	let (ready, activated) = tokio::sync::oneshot::channel();
	tx.send(VideoPacketMessage::BeginEpoch {
		preserve_pause: false,
		generation: next.generation(),
		context: VideoStreamContext::default(),
		ready,
	})
	.await
	.unwrap();
	activated.await.unwrap();
	assert!(
		delivers(&tx, &resumed, 0x44).await,
		"the activated current generation receives video"
	);
	assert!(!receives(&client, 0x44).await);
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}

/// Jumbo packets passed their test on the way to the client's old address. The key frame
/// for the new one must not need them; only a new connection may ask for them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_moves_gets_normal_packets_until_it_connects_again() {
	use crate::session::authorization::ClientMover;
	use crate::session::stream::encryption::EncryptionMode;
	use tokio::net::UdpSocket;
	let socket = UdpGsoSocket::new("0.0.0.0", 0).await.unwrap();
	let port = socket.local_addr().unwrap().port();
	let path = socket.jumbo_path();
	let packet_size = || path.packet_size(8192, 1_000_000);
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (authorization_tx, authorization_rx) = test_authorization("127.0.0.1");
	authorization_tx.send_modify(|authorization| {
		authorization.require_session_id();
		authorization.record_encryption_mode(EncryptionMode::Mandatory);
	});
	PacketSender {
		packets: rx,
		pauses: watch::channel(0u64).1,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: MediaDemand::new(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	start.open();
	let ping = session_ping(&authorization_tx.borrow(), 1);
	let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	client.send_to(&ping, ("127.0.0.1", port)).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	assert_eq!(packet_size(), 8192);

	let moved = "127.0.0.2".parse().unwrap();
	assert!(ClientMover::new(&authorization_tx).move_client(
		AuthorizationGeneration::new(1),
		moved,
		Default::default()
	));
	let client = UdpSocket::bind("127.0.0.2:0").await.unwrap();
	client.send_to(&ping, ("127.0.0.1", port)).await.unwrap();
	eventually(|| packet_size() < 1400).await;

	// A change of mode goes on with the same connection, a resume does not.
	for (generation, jumbo) in [(1, false), (2, true)] {
		let (ready, activated) = tokio::sync::oneshot::channel();
		tx.send(VideoPacketMessage::BeginEpoch {
			preserve_pause: false,
			generation: AuthorizationGeneration::new(generation),
			context: VideoStreamContext::default(),
			ready,
		})
		.await
		.unwrap();
		activated.await.unwrap();
		assert_eq!(packet_size() == 8192, jumbo, "{generation}");
	}
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}

/// Review 2026-10-05 SEC-001 under load: a resume that replaces the grant
/// while a paced send is blocked stops it, discards the batch and releases
/// its network credit; queued batches of the old epoch are discarded too.
/// A client on another address then needs its own discovery and epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authorization_replacement_interrupts_a_blocked_send() {
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	use std::time::Duration;
	use tokio::net::UdpSocket;
	let mut socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	socket.force_no_gso_for_test();
	socket.faults.stall_after = Some(1);
	let server = socket.local_addr().unwrap();
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (authorization_tx, authorization_rx) = test_authorization("127.0.0.1");
	PacketSender {
		packets: rx,
		pauses: watch::channel(0u64).1,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: MediaDemand::new(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 120,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	start.open();
	let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	client.send_to(b"PING", server).await.unwrap();
	tokio::time::sleep(Duration::from_millis(20)).await;
	let credits = Arc::new(AtomicUsize::new(3));
	let mut completions = Vec::new();
	for _ in 0..3 {
		let mut batch = shard_batch::ShardBuf::new(3, 64, 0).into_batch();
		batch.hold_until_release(shard_batch::NetworkCredit::new(credits.clone()));
		let (sent, completed) = std::sync::mpsc::sync_channel(1);
		batch.set_send_completion(sent);
		completions.push(completed);
		tx.send(VideoPacketMessage::Batch(batch)).await.unwrap();
	}
	// The first datagram was submitted; the rest of the batch is blocked.
	tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut [0; 64]))
		.await
		.unwrap()
		.unwrap();
	// A client on another address resumes.
	let resumed_authorization = crate::session::authorization::StreamAuthorization::new(
		AuthorizationGeneration::new(2),
		"127.0.0.2".parse().unwrap(),
	)
	.unwrap();
	authorization_tx.send_replace(resumed_authorization);
	for completion in &completions {
		let completion = completion.recv_timeout(Duration::from_secs(1)).unwrap();
		assert_eq!(completion.disposition, shard_batch::CompletionDisposition::Discarded);
	}
	assert_eq!(credits.load(Ordering::Relaxed), 0, "every old-epoch credit is released");
	assert!(
		tokio::time::timeout(Duration::from_millis(50), client.recv_from(&mut [0; 64]))
			.await
			.is_err()
	);
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
		.await
		.unwrap();
}

/// Review 2026-10-05 PERF-001: every pause (urgent notification or the
/// ordered barrier) clears media demand. Activation alone must not consume
/// the first recovery frame before the client discovers its video endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_media_waits_for_the_current_video_endpoint() {
	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let server = socket.local_addr().unwrap();
	let stop = ShutdownManager::new();
	let start = StartLatch::new();
	let (tx, rx) = mpsc::channel(16);
	let (pause_tx, pause_rx) = watch::channel(0u64);
	let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
	let demand = MediaDemand::new();
	PacketSender {
		packets: rx,
		pauses: pause_rx,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: demand.clone(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(start.waiter(), worker(&stop));
	start.open();
	let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let demand = &demand;
	let wait_for_demand = |wanted| eventually(move || demand.wanted() == wanted);
	client.send_to(b"PING", server).await.unwrap();
	wait_for_demand(true).await;
	let activate = || async {
		let (ready, activated) = tokio::sync::oneshot::channel();
		tx.send(VideoPacketMessage::BeginEpoch {
			preserve_pause: false,
			context: VideoStreamContext::default(),
			generation: AuthorizationGeneration::new(1),
			ready,
		})
		.await
		.unwrap();
		activated.await.unwrap();
	};
	// Ordered barrier.
	let (paused, acknowledged) = tokio::sync::oneshot::channel();
	tx.send(VideoPacketMessage::Pause(paused)).await.unwrap();
	acknowledged.await.unwrap();
	assert!(!demand.wanted());
	activate().await;
	assert!(
		!demand.wanted(),
		"activation must retain recovery until a video endpoint exists"
	);
	client.send_to(b"PING", server).await.unwrap();
	wait_for_demand(true).await;
	// Urgent notification alone.
	pause_tx.send_modify(|g| *g += 1);
	wait_for_demand(false).await;
	// The other ordering is valid too: discovery during pause cannot
	// resume capture, but must be usable as soon as PLAY activates it.
	client.send_to(b"PING", server).await.unwrap();
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	assert!(!demand.wanted());
	activate().await;
	wait_for_demand(true).await;
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}

/// Review 2026-10-05 STAB-002: the one-shot media latch gates media, not
/// lifecycle commands. A client that completes PLAY and disappears before
/// `StartB` leaves workers that a reconnect ANNOUNCE must still be able to
/// pause; acknowledging must not open delivery or the latch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_is_acknowledged_before_start() {
	use std::time::Duration;
	let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
	let server = socket.local_addr().unwrap();
	let stop = ShutdownManager::new();
	let (mut handle, _probe) = VideoStreamHandle::for_test();
	let (tx, rx) = mpsc::channel(16);
	handle.packet_tx = tx.clone();
	let (pause_tx, pause_rx) = watch::channel(0u64);
	handle.pause_tx = pause_tx;
	let (_authorization, authorization_rx) = test_authorization("127.0.0.1");
	PacketSender {
		packets: rx,
		pauses: pause_rx,
		socket,
		authorization: authorization_rx,
		generation: AuthorizationGeneration::new(1),
		demand: MediaDemand::new(),
		stop: stop.clone(),
		pacing: None,
		measured_pace_bps: 0,
		loss_pace: Default::default(),
		fps: 60,
		log_stats: false,
		counters: Default::default(),
	}
	.spawn(handle.start.waiter(), worker(&stop));
	let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	client.send_to(b"PING", server).await.unwrap();
	let paused = tokio::time::timeout(Duration::from_secs(5), handle.pause_for_reconfigure()).await;
	assert!(
		matches!(paused, Ok(Ok(()))),
		"review 2026-10-05 STAB-002: video pause was not acknowledged before StartB ({paused:?})"
	);
	assert!(!handle.start.is_open(), "pausing must not open the media latch");
	send_frame(&tx, 0x5a).await;
	assert!(!receives(&client, 0x5a).await, "no media before StartB");
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
		.await
		.unwrap();
}

/// Automatic parity comes off the bitrate while the stream runs, so none is
/// taken off before; PyroWave keeps the host's settings.
#[test]
fn a_clients_error_correction_replaces_the_hosts_except_for_pyrowave() {
	let config = VideoStreamConfig::default();
	let mut ctx = VideoStreamContext {
		fec_choice: FecChoice::Auto,
		..Default::default()
	};
	assert_eq!(config.fec(&ctx).reserved(), 0);
	ctx.fec_choice = FecChoice::Fixed(30);
	assert_eq!(config.fec(&ctx).reserved(), 30);
	ctx.format.codec = VideoCodec::PyroWave;
	assert_eq!(config.fec(&ctx).reserved(), 20);
}

/// The negotiated PyroWave bitrate is bounded by the host's link at the
/// least FEC the stream can use; automatic FEC then only has the headroom.
#[test]
fn pyrowave_link_bitrate_uses_the_least_fec() {
	let ctx = VideoStreamContext {
		packet_size: 1392,
		link_mbps: 2_500,
		..Default::default()
	};
	let at = |fec| link_budget::max_video_bitrate(2_500, 1392, fec).map(|bps| bps as usize);
	let auto = VideoStreamConfig {
		fec_mode: FecMode::Auto,
		fec_percentage: 20,
		fec_min_percentage: 0,
		fec_max_percentage: 25,
		..Default::default()
	};
	assert_eq!(auto.pyrowave_link_bitrate(&ctx), at(0));
	let fixed = VideoStreamConfig {
		fec_mode: FecMode::Fixed,
		fec_percentage: 20,
		..Default::default()
	};
	assert_eq!(fixed.pyrowave_link_bitrate(&ctx), at(20));
	let unknown = VideoStreamContext { link_mbps: 0, ..ctx };
	assert_eq!(auto.pyrowave_link_bitrate(&unknown), None);
	assert_eq!(
		ctx.changed_fields(&VideoStreamContext {
			link_mbps: 1_000,
			..ctx.clone()
		}),
		vec!["host link speed"]
	);
}

#[test]
fn the_sdr_presentation_of_a_client_requires_a_new_stream_epoch() {
	let records = VideoStreamContext::default();
	assert!(records.changed_fields(&records).is_empty());
	// A Nightjar reconnect onto another record client's epoch rebuilds the
	// encoder, whose SDR handling differs.
	let nightjar = VideoStreamContext {
		pyrowave_sdr_as_sdr: true,
		..records.clone()
	};
	assert_eq!(records.changed_fields(&nightjar), vec!["PyroWave SDR presentation"]);
}

/// A reconnect that asks for the other SDR matrix gets a new encoder and
/// converter, in an SDR stream and in an HDR stream whose own matrix stays.
#[test]
fn a_changed_sdr_matrix_requires_a_new_stream_epoch() {
	let with = |format: NegotiatedVideoFormat| VideoStreamContext {
		format,
		..Default::default()
	};
	let sdr = NegotiatedVideoFormat::sdr(
		VideoCodec::Hevc,
		ChromaFormat::Yuv420,
		BitDepth::Eight,
		ColorRange::Limited,
	);
	assert_eq!(
		with(sdr).changed_fields(&with(sdr.with_bt601_sdr())),
		vec!["matrix coefficients"]
	);
	assert_eq!(
		with(sdr.with_bt601_sdr()).changed_fields(&with(sdr)),
		vec!["matrix coefficients"]
	);
	assert!(
		with(sdr.with_bt601_sdr())
			.changed_fields(&with(sdr.with_bt601_sdr()))
			.is_empty()
	);
	let hdr = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
	assert_eq!(
		with(hdr).changed_fields(&with(hdr.with_bt601_sdr())),
		vec!["SDR matrix coefficients"]
	);
}

#[test]
fn compositor_output_mode_tracks_display_and_auto_hdr_inputs() {
	let active = valid_context();
	let diagnostics_formats = [
		VideoStreamContext {
			format: NegotiatedVideoFormat::sdr(
				VideoCodec::PyroWave,
				ChromaFormat::Yuv444,
				BitDepth::Ten,
				ColorRange::Full,
			),
			..active.clone()
		},
		VideoStreamContext {
			format: NegotiatedVideoFormat::sdr(VideoCodec::Av1, ChromaFormat::Yuv420, BitDepth::Ten, ColorRange::Full),
			..active.clone()
		},
	];
	let base = active.output_mode(CapturePacing::Fixed);
	for requested in diagnostics_formats {
		assert!(!active.changed_fields(&requested).is_empty());
		let mode = requested.output_mode(CapturePacing::Fixed);
		assert_eq!(
			mode.auto_hdr_output,
			Some((requested.format, requested.auto_hdr_permission))
		);
		assert_ne!(mode.auto_hdr_output, base.auto_hdr_output);
		assert_eq!(
			crate::session::capture::OutputMode {
				auto_hdr_output: base.auto_hdr_output,
				..mode
			},
			base
		);
	}
	let veto = VideoStreamContext {
		auto_hdr_permission: crate::session::auto_hdr::ClientPermission::Veto,
		..active.clone()
	};
	assert_eq!(active.changed_fields(&veto), vec!["Auto HDR permission"]);
	assert_ne!(
		veto.output_mode(CapturePacing::Fixed).auto_hdr_output,
		base.auto_hdr_output
	);

	let mut hlg = VideoStreamContext {
		format: NegotiatedVideoFormat::hlg(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited),
		auto_hdr_permission: crate::session::auto_hdr::ClientPermission::Allow,
		..active.clone()
	};
	let static_output = hlg.output_mode(CapturePacing::Fixed);
	assert!(static_output.auto_hdr_output.is_some());
	assert_eq!(static_output, hlg.clone().output_mode(CapturePacing::Fixed));
	hlg.dolby_vision = Some(DolbyVisionProfile::Hlg);
	assert!(hlg.output_mode(CapturePacing::Fixed).auto_hdr_output.is_none());
	hlg.dolby_vision = None;
	assert_eq!(hlg.output_mode(CapturePacing::Fixed), static_output);

	let media_only = [
		VideoStreamContext {
			bitrate: 150_000_000,
			..active.clone()
		},
		VideoStreamContext {
			adaptive_bitrate: !active.adaptive_bitrate,
			..active.clone()
		},
		VideoStreamContext {
			packet_size: 1024,
			minimum_fec_packets: 4,
			qos: !active.qos,
			encrypt_video: !active.encrypt_video,
			max_reference_frames: 4,
			..active.clone()
		},
	];
	for requested in media_only {
		assert!(!active.changed_fields(&requested).is_empty());
		assert_eq!(
			requested.output_mode(CapturePacing::Fixed),
			active.output_mode(CapturePacing::Fixed),
			"{requested:?}"
		);
	}
	let display = [
		VideoStreamContext {
			width: 2560,
			height: 1440,
			..active.clone()
		},
		VideoStreamContext {
			fps: 60,
			..active.clone()
		},
		VideoStreamContext {
			format: NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited),
			..active.clone()
		},
	];
	for requested in display {
		assert_ne!(
			requested.output_mode(CapturePacing::Fixed),
			active.output_mode(CapturePacing::Fixed),
			"{requested:?}"
		);
	}
}

#[test]
fn stats_logging_defaults_on_and_roundtrips_explicit_choice() {
	let config: VideoStreamConfig = toml::from_str("").unwrap();
	assert!(config.log_stats);
	for enabled in [false, true] {
		let root: crate::config::Config = toml::from_str(&format!("[stream.video]\nlog_stats = {enabled}")).unwrap();
		let config = root.stream.video;
		assert_eq!(config.log_stats, enabled);
		let roundtrip: VideoStreamConfig = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
		assert_eq!(roundtrip.log_stats, enabled);
	}
}

fn config(max_packet_size: usize) -> VideoStreamConfig {
	VideoStreamConfig {
		max_packet_size,
		..Default::default()
	}
}

#[test]
fn no_cap_honors_requested() {
	assert_eq!(config(0).clamp_packet_size(1392, false), 1392);
}

#[test]
fn smaller_client_request_is_honored() {
	assert_eq!(config(1200).clamp_packet_size(1024, false), 1024);
}

#[test]
fn larger_client_request_is_capped() {
	assert_eq!(config(1200).clamp_packet_size(1392, false), 1200);
}

#[test]
fn encrypted_cap_preserves_the_configured_wire_size() {
	// Moonlight announces 1392 - 32 for an encrypted 1392-byte stream.
	assert_eq!(config(1376).clamp_packet_size(1360, true), 1344);
	assert_eq!(config(1376).clamp_packet_size(1300, true), 1300);
	let wire = |size, encrypted| packetizer::wire_shard_size(size, encrypted).unwrap();
	assert_eq!(wire(config(1376).clamp_packet_size(1360, true), true), 1376 + 16);
	assert_eq!(wire(config(1376).clamp_packet_size(1392, false), false), 1376 + 16);
}

fn valid_context() -> VideoStreamContext {
	VideoStreamContext {
		width: 3840,
		height: 2160,
		fps: 120,
		packet_size: 1392,
		bitrate: 900_000_000,
		format: NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Limited,
		),
		max_reference_frames: 1,
		..Default::default()
	}
}

#[test]
fn packed_chroma_changes_the_encoder_epoch_without_changing_the_capture_size() {
	let base = VideoStreamContext {
		width: 1920,
		height: 1080,
		..valid_context()
	};
	let mut packed = VideoStreamContext {
		packed_chroma: true,
		..base.clone()
	};
	assert_eq!(packed.changed_fields(&base), ["packed full chroma"]);
	assert!(packed.changed_fields(&packed.clone()).is_empty());
	assert_eq!(packed.encoder_extent(), Some((1920, 2160)));
	assert_eq!((packed.width, packed.height), (1920, 1080));
	assert!(packed.validate().is_ok());
	packed.format.chroma = ChromaFormat::Yuv444;
	assert!(packed.validate().is_err());
}

#[test]
fn high_end_contexts_validate() {
	for (width, height, fps, bitrate) in [
		(3840, 2160, 120, 650_000_000),
		(3840, 2160, 144, 900_000_000),
		(3840, 2160, 240, 900_000_000),
		(7680, 4320, 60, 900_000_000),
		(2560, 1440, 500, 150_000_000),
	] {
		for encrypt_video in [false, true] {
			let context = VideoStreamContext {
				width,
				height,
				fps,
				bitrate,
				encrypt_video,
				..valid_context()
			};
			assert_eq!(context.validate(), Ok(()), "{width}x{height}@{fps} {bitrate}");
		}
	}
	// PyroWave budgets beyond the conventional encoder's 32-bit range.
	let pyrowave = VideoStreamContext {
		bitrate: u32::MAX as usize + 1,
		format: NegotiatedVideoFormat::sdr(
			VideoCodec::PyroWave,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Full,
		),
		..valid_context()
	};
	assert_eq!(pyrowave.validate(), Ok(()));
}

/// Every extent the converter handles is accepted unless the codec cannot
/// represent it exactly: odd 4:2:0 extents for H.264 and HEVC.
#[test]
fn unaligned_extents_validate_where_the_codec_represents_them() {
	let context = |codec, chroma, width, height| VideoStreamContext {
		width,
		height,
		format: NegotiatedVideoFormat::sdr(codec, chroma, BitDepth::Eight, ColorRange::Limited),
		..valid_context()
	};
	for (width, height) in [(1366, 768), (3440, 1440), (2, 2), (1920, 1082)] {
		for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
			for chroma in [ChromaFormat::Yuv420, ChromaFormat::Yuv444] {
				let context = context(codec, chroma, width, height);
				assert_eq!(context.validate(), Ok(()), "{codec} {chroma:?} {width}x{height}");
			}
		}
	}
	for (width, height) in [(1365, 767), (1920, 1081), (1, 1), (3, 5)] {
		for codec in [VideoCodec::H264, VideoCodec::Hevc] {
			let error = context(codec, ChromaFormat::Yuv420, width, height)
				.validate()
				.unwrap_err();
			assert!(error.contains("odd extent"), "{error}");
			assert_eq!(context(codec, ChromaFormat::Yuv444, width, height).validate(), Ok(()));
		}
		assert_eq!(
			context(VideoCodec::Av1, ChromaFormat::Yuv420, width, height).validate(),
			Ok(())
		);
	}
}

#[test]
fn degenerate_contexts_are_rejected() {
	let cases: [fn(&mut VideoStreamContext); 11] = [
		|c| c.fps = 0,
		|c| c.width = 0,
		|c| c.height = 0,
		|c| c.width = 16_385,
		|c| c.fps = u32::MAX,
		|c| c.bitrate = 0,
		|c| c.bitrate = u32::MAX as usize + 1,
		|c| c.packet_size = 0,
		|c| c.packet_size = 23,
		|c| c.packet_size = gso_socket::MAX_UDP_PAYLOAD,
		|c| c.packet_size = usize::MAX,
	];
	for (index, mutate) in cases.iter().enumerate() {
		let mut context = valid_context();
		mutate(&mut context);
		assert!(context.validate().is_err(), "case {index}: {context:?}");
	}
	// Largest datagram-sized packets: encryption costs exactly its prefix.
	let largest = gso_socket::MAX_UDP_PAYLOAD - 16;
	let plain = VideoStreamContext {
		packet_size: largest,
		..valid_context()
	};
	assert_eq!(plain.validate(), Ok(()));
	let encrypted = VideoStreamContext {
		encrypt_video: true,
		..plain.clone()
	};
	assert!(encrypted.validate().is_err());
	let encrypted = VideoStreamContext {
		packet_size: largest - packetizer::ENC_PREFIX_SIZE,
		..encrypted
	};
	assert_eq!(encrypted.validate(), Ok(()));
	let minimum = VideoStreamContext {
		packet_size: packetizer::MIN_VIDEO_PACKET_SIZE,
		..valid_context()
	};
	assert_eq!(minimum.validate(), Ok(()));
	// The first shard also carries a negotiated capture time.
	let timed = VideoStreamContext {
		capture_timing: true,
		..minimum
	};
	assert!(timed.validate().is_err());
	let timed = VideoStreamContext {
		packet_size: packetizer::MIN_TIMED_VIDEO_PACKET_SIZE,
		..timed
	};
	assert_eq!(timed.validate(), Ok(()));
}

#[test]
fn undersized_cap_is_ignored() {
	assert_eq!(config(50).clamp_packet_size(1392, false), 1392);
}

#[test]
fn conventional_frame_pacing_bounds_burst_rate_without_slot_compression() {
	let mut hevc = valid_context();
	hevc.format = NegotiatedVideoFormat::sdr(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Ten, ColorRange::Full);
	hevc.bitrate = 111_904_000;
	hevc.fps = 60;
	hevc.link_mbps = 2_500;
	let pacing = hevc.frame_pacing().expect("HEVC must be burst-paced");
	assert_eq!(pacing.bitrate_bps, 111_904_000);
	assert_eq!(pacing.frame_interval, std::time::Duration::ZERO);
	assert_eq!(pacing.burst_bps, 111_904_000 * 4);
	assert_eq!(pacing.link_bps, link_budget::usable_link_bps(2_500));

	// On a 1 GbE link, high-bitrate conventional streams stay within the 80% burst share.
	let mut high_1g = hevc.clone();
	high_1g.bitrate = 250_000_000;
	high_1g.link_mbps = 1_000;
	let pacing_1g = high_1g.frame_pacing().unwrap();
	assert_eq!(pacing_1g.burst_bps, 800_000_000);
	assert_eq!(pacing_1g.link_bps, link_budget::usable_link_bps(1_000));

	// Between two wired ends of known speed, frames leave at the burst share of the slower link,
	// also after the bitrate changed.
	let mut wired = hevc.clone();
	wired.client_link_mbps = 1_000;
	wired.pace_by_link(PyroWavePacing::Auto);
	let paced = wired.frame_pacing().unwrap();
	assert_eq!(paced.burst_bps, 800_000_000);
	assert_eq!(paced.link_bps, link_budget::usable_link_bps(1_000));
	assert_eq!(paced.frame_interval, std::time::Duration::ZERO);
	assert_eq!(wired.conventional_burst_bps(20_000_000), 800_000_000);
	assert_eq!(hevc.conventional_burst_bps(30_000_000), 120_000_000);

	// Any other way to the client keeps the multiple of the bitrate.
	use PyroWavePacing::{Auto, Bitrate, Link};
	for (mode, host, client) in [
		(Auto, 2_500, 0),
		(Link, 2_500, 0),
		(Auto, 0, 1_000),
		(Link, 0, 1_000),
		(Bitrate, 2_500, 1_000),
	] {
		let mut other = hevc.clone();
		(other.link_mbps, other.client_link_mbps) = (host, client);
		let expected = VideoStreamContext {
			client_link_mbps: 0,
			..other.clone()
		}
		.frame_pacing();
		other.pace_by_link(mode);
		assert_eq!(other.frame_pacing(), expected, "{mode:?} {host} {client}");
		assert_eq!(other.frame_pacing().unwrap().burst_bps, 111_904_000 * 4);
	}

	// PyroWave keeps its frame-interval and link/bitrate pacing contract.
	let mut pw = hevc;
	pw.format.codec = VideoCodec::PyroWave;
	pw.pacing_link_mbps = 0;
	let pw_pacing = pw.frame_pacing().unwrap();
	assert_eq!(pw_pacing.frame_interval, std::time::Duration::from_secs(1) / 60);
	assert_eq!(pw_pacing.burst_bps, 0);
	// The pace the client measured is the burst rate as it is, not a share of a link.
	pw.pacing_link_mbps = 1_000;
	assert_eq!(pw.frame_pacing().unwrap().burst_bps, 800_000_000);
	pw.measured_pace_mbps = 950;
	assert_eq!(pw.frame_pacing().unwrap().burst_bps, 950_000_000);
	assert_eq!(pw.measured_pace_bps(), 950_000_000);
	pw.format.codec = VideoCodec::Hevc;
	assert_eq!(pw.measured_pace_bps(), 0);
}
