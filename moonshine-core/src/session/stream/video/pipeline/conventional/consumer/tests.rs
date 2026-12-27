use super::*;
use crate::session::authorization::StreamAuthorization;
use crate::session::browser::BrowserEndpoint;
use crate::session::ids::AuthorizationGeneration;
use crate::session::keys::ActiveKeys;
use crate::session::stream::video::pipeline::backend::EncodeError;
use crate::session::stream::video::{VideoStreamConfig, VideoStreamContext};

/// The consumer only hands a browser's frame over. Its statistics follow once, when the frame is
/// sent or dropped; here it is dropped, so nothing counts as sent.
#[tokio::test]
async fn a_browser_frame_is_counted_when_it_is_done_and_not_when_it_is_handed_over() {
	let (_keys, keys_rx) = watch::channel(ActiveKeys::for_test([0; 16], 0));
	let (messages_tx, messages_rx) = mpsc::channel(2);
	let (packet_tx, mut packet_rx) = mpsc::channel(2);
	let (stats_tx, mut stats_rx) = broadcast::channel(4);
	let (idr_tx, _) = broadcast::channel(1);
	let (endpoint, _link) = BrowserEndpoint::new();
	let browser = StreamAuthorization::new(AuthorizationGeneration::new(1), std::net::Ipv4Addr::LOCALHOST.into())
		.unwrap()
		.with_browser(Some(endpoint));
	let credits = Arc::new(FrameCredits::new(2));
	let consumer = tokio::spawn(run_packet_consumer(
		messages_rx,
		ConsumerOutputs {
			packets: packet_tx,
			stats: stats_tx,
			telemetry: Default::default(),
			context: VideoStreamContext {
				fps: 60,
				..Default::default()
			},
			config: VideoStreamConfig::default(),
			handover: Default::default(),
			jumbo: Default::default(),
		},
		Packetizer::new(false, keys_rx),
		EncoderLink {
			credits: credits.clone(),
			key_frame: idr_tx,
			parity_level: Default::default(),
			packet_buffers: None,
			done: Default::default(),
		},
		watch::channel(FrameFecStatus::default()).1,
		watch::channel(LossReport::default()).1,
		watch::channel(browser).1,
	));
	let now = Instant::now();
	let context = FrameContext {
		created_at: now,
		source_time: now,
		new_content: true,
		vrr_capture: false,
		capture_origin: CaptureOrigin::default(),
		channel_wait: Duration::ZERO,
		import: Duration::ZERO,
		convert: Duration::ZERO,
		slot_wait: Duration::ZERO,
		outstanding: 1,
		submit: Duration::ZERO,
		submitted_at: now,
		inject_hdr: false,
		recovers_invalidation: false,
		hdr_metadata: None,
		buffer_index: 0,
	};
	let (encoded, future) = tokio::sync::oneshot::channel();
	let packet = Packet {
		data: vec![0, 0, 0, 1, 0x65, 7, 7, 7],
		is_key_frame: true,
		asks_acknowledgement: false,
	};
	assert!(encoded.send(Ok(packet)).is_ok());
	let (credit, _) = credits.take();
	messages_tx
		.send(ConsumerMessage::Frame(context, PacketFuture::Native(future), credit))
		.await
		.unwrap_or_else(|_| panic!("the consumer stopped"));
	drop(messages_tx);
	let Some(VideoPacketMessage::Encoded(frame)) = packet_rx.recv().await else {
		panic!("expected the encoded frame");
	};
	consumer.await.unwrap().unwrap();
	assert!(stats_rx.try_recv().is_err(), "nothing was sent yet");
	assert_eq!(credits.outstanding(), 1);
	drop(frame);
	assert_eq!(credits.outstanding(), 0);
	let stats = stats_rx.try_recv().unwrap();
	assert_eq!((stats.frame_number, stats.encoded_bytes), (1, 8));
	assert_eq!((stats.packet_count, stats.wire_bytes), (0, 0));
	assert!(stats_rx.try_recv().is_err(), "each frame counts once");
}

/// A frame waits for the encoder's input before it is converted, and readers of the
/// statistics expect that wait as a part of the conversion.
#[tokio::test]
async fn the_conversion_includes_the_wait_for_the_encoder() {
	let ms = Duration::from_millis;
	let (_keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
	let (packets, mut sent) = mpsc::channel(4);
	let (stats_tx, mut stats) = broadcast::channel(4);
	let authorization = StreamAuthorization::new(AuthorizationGeneration::new(1), std::net::Ipv4Addr::LOCALHOST.into())
		.unwrap()
		.with_browser(Some(BrowserEndpoint::new().0));
	let credits = Arc::new(FrameCredits::new(3));
	let (frames, messages) = mpsc::channel(4);
	for (convert, slot_wait) in [(5, 0), (10, 4), (0, 0)] {
		let now = Instant::now();
		let context = FrameContext {
			created_at: now,
			source_time: now,
			new_content: true,
			vrr_capture: false,
			capture_origin: CaptureOrigin::default(),
			channel_wait: Duration::ZERO,
			import: Duration::ZERO,
			convert: ms(convert),
			slot_wait: ms(slot_wait),
			outstanding: 1,
			submit: Duration::ZERO,
			submitted_at: now,
			inject_hdr: false,
			recovers_invalidation: false,
			hdr_metadata: None,
			buffer_index: 0,
		};
		let (encoded, future) = tokio::sync::oneshot::channel();
		let packet = Packet {
			is_key_frame: true,
			asks_acknowledgement: false,
			data: vec![0; 64],
		};
		assert!(encoded.send(Ok(packet)).is_ok());
		let message = ConsumerMessage::Frame(context, PacketFuture::Native(future), credits.take().0);
		assert!(frames.send(message).await.is_ok());
	}
	drop(frames);
	run_packet_consumer(
		messages,
		ConsumerOutputs {
			packets,
			stats: stats_tx,
			telemetry: Default::default(),
			context: crate::session::stream::video::VideoStreamContext {
				fps: 60,
				..Default::default()
			},
			config: Default::default(),
			handover: Default::default(),
			jumbo: Default::default(),
		},
		Packetizer::new(false, keys_rx),
		EncoderLink {
			credits,
			key_frame: broadcast::channel(1).0,
			parity_level: Default::default(),
			packet_buffers: None,
			done: Default::default(),
		},
		watch::channel(Default::default()).1,
		watch::channel(Default::default()).1,
		watch::channel(authorization).1,
	)
	.await
	.unwrap();
	while sent.recv().await.is_some() {}
	let mut seen = Vec::new();
	while let Ok(frame) = stats.try_recv() {
		seen.push((frame.convert, frame.slot_wait));
	}
	assert_eq!(seen, [(ms(5), ms(0)), (ms(14), ms(4)), (ms(0), ms(0))]);
}

/// Frames that cannot be read back ask for a new encoder instead of ending the
/// stream, and the client's numbers are left for it.
#[tokio::test]
async fn unreadable_frames_ask_for_a_new_encoder_and_leave_the_clients_numbers() {
	let (_keys, keys_rx) = watch::channel(ActiveKeys::for_test([0; 16], 0));
	let (messages_tx, messages_rx) = mpsc::channel(8);
	let (packet_tx, mut packet_rx) = mpsc::channel(8);
	let (idr_tx, _) = broadcast::channel(8);
	let credits = Arc::new(FrameCredits::new(8));
	let done: Arc<std::sync::OnceLock<String>> = Default::default();
	let handover = crate::session::stream::video::pipeline::io::Handover::default();
	let consumer = tokio::spawn(run_packet_consumer(
		messages_rx,
		ConsumerOutputs {
			packets: packet_tx,
			stats: broadcast::channel(8).0,
			telemetry: Default::default(),
			context: VideoStreamContext {
				fps: 60,
				packet_size: 1024,
				..Default::default()
			},
			config: VideoStreamConfig::default(),
			handover: handover.clone(),
			jumbo: Default::default(),
		},
		Packetizer::new(false, keys_rx),
		EncoderLink {
			credits: credits.clone(),
			key_frame: idr_tx,
			parity_level: Default::default(),
			packet_buffers: None,
			done: done.clone(),
		},
		watch::channel(FrameFecStatus::default()).1,
		watch::channel(LossReport::default()).1,
		watch::channel(
			StreamAuthorization::new(AuthorizationGeneration::new(1), std::net::Ipv4Addr::LOCALHOST.into()).unwrap(),
		)
		.1,
	));
	let send = async |result: Result<Packet, EncodeError>| {
		let now = Instant::now();
		let context = FrameContext {
			created_at: now,
			source_time: now,
			new_content: true,
			vrr_capture: false,
			capture_origin: CaptureOrigin::default(),
			channel_wait: Duration::ZERO,
			import: Duration::ZERO,
			convert: Duration::ZERO,
			slot_wait: Duration::ZERO,
			outstanding: 1,
			submit: Duration::ZERO,
			submitted_at: now,
			inject_hdr: false,
			recovers_invalidation: false,
			hdr_metadata: None,
			buffer_index: 0,
		};
		let (encoded, future) = tokio::sync::oneshot::channel();
		assert!(encoded.send(result).is_ok());
		let message = ConsumerMessage::Frame(context, PacketFuture::Native(future), credits.take().0);
		assert!(messages_tx.send(message).await.is_ok(), "the consumer goes on");
	};
	send(Ok(Packet {
		data: vec![0, 0, 0, 1, 0x65, 7, 7, 7],
		is_key_frame: true,
		asks_acknowledgement: false,
	}))
	.await;
	assert!(matches!(packet_rx.recv().await, Some(VideoPacketMessage::Batch(_))));
	for wait in [0, 1100, 1000] {
		tokio::time::sleep(Duration::from_millis(wait)).await;
		assert!(done.get().is_none());
		send(Err(EncodeError::native("corrupt"))).await;
	}
	send(Err(EncodeError::native("still corrupt"))).await;
	drop(messages_tx);
	consumer.await.unwrap().unwrap();
	assert_eq!(done.get().map(String::as_str), Some("Readback failed: corrupt"));
	assert_eq!(handover.frames(), Some(1), "only frames that were sent count");
	assert_eq!(credits.outstanding(), 0);
}
