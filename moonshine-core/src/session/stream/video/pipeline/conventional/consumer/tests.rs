use super::*;
use crate::session::authorization::StreamAuthorization;
use crate::session::browser::BrowserEndpoint;
use crate::session::ids::AuthorizationGeneration;
use crate::session::keys::ActiveKeys;
use crate::session::stream::video::pipeline::backend::EncodeError;
use crate::session::stream::video::pipeline::credits::DEFAULT_FRAMES_IN_FLIGHT;
use crate::session::stream::video::{DolbyVisionProfile, TransferFunction, VideoStreamConfig, VideoStreamContext};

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
			generation: AuthorizationGeneration::FIRST,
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
		auto_hdr: None,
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
		luminance: None,
		inject_hdr10_plus: false,
		inject_dolby_vision: false,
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
			auto_hdr: None,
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
			luminance: None,
			inject_hdr10_plus: false,
			inject_dolby_vision: false,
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
			generation: AuthorizationGeneration::FIRST,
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
			generation: AuthorizationGeneration::FIRST,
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
			auto_hdr: None,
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
			luminance: None,
			inject_hdr10_plus: false,
			inject_dolby_vision: false,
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

async fn receive(packets: &mut mpsc::Receiver<VideoPacketMessage>) -> Option<VideoPacketMessage> {
	tokio::time::timeout(Duration::from_secs(2), packets.recv())
		.await
		.expect("packet consumer stalled")
}

#[tokio::test]
async fn hdr_luminance_and_hdr10_plus_follow_packet_futures_across_drops_and_resume() {
	dynamic_metadata_follows_packet_futures(VideoCodec::Hevc, None).await;
	dynamic_metadata_follows_packet_futures(VideoCodec::Av1, None).await;
}

#[tokio::test]
async fn dolby_vision_follows_packet_futures_across_drops_and_resume() {
	dynamic_metadata_follows_packet_futures(VideoCodec::Hevc, Some(DolbyVisionProfile::Pq)).await;
	dynamic_metadata_follows_packet_futures(VideoCodec::Hevc, Some(DolbyVisionProfile::Hlg)).await;
}

async fn dynamic_metadata_follows_packet_futures(codec: VideoCodec, dolby_vision: Option<DolbyVisionProfile>) {
	use tokio::sync::oneshot;

	#[derive(Clone, Default)]
	struct Trace(Arc<std::sync::Mutex<Vec<u8>>>);
	impl std::io::Write for Trace {
		fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend(data);
			Ok(data.len())
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	let trace = Trace::default();
	let writer = trace.clone();
	let _subscriber = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_ansi(false)
			.with_max_level(tracing::Level::TRACE)
			.with_writer(move || writer.clone())
			.finish(),
	);

	let first = AuthorizationGeneration::FIRST;
	let resumed = AuthorizationGeneration::new(2);
	let authorization =
		|generation| StreamAuthorization::new(generation, std::net::Ipv4Addr::LOCALHOST.into()).unwrap();
	let (auth, auth_rx) = watch::channel(authorization(first));
	let (_keys, keys) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
	let (tx, rx) = mpsc::channel(4);
	let (packets, mut received) = mpsc::channel(4);
	let credits = Arc::new(FrameCredits::new(DEFAULT_FRAMES_IN_FLIGHT));
	let mut format = crate::session::stream::video::NegotiatedVideoFormat::hdr10(
		codec,
		crate::session::stream::video::ChromaFormat::Yuv420,
		Default::default(),
	);
	if dolby_vision == Some(DolbyVisionProfile::Hlg) {
		format.transfer = TransferFunction::Hlg;
	}
	let consumer = tokio::spawn(run_packet_consumer(
		rx,
		ConsumerOutputs {
			packets,
			jumbo: Default::default(),
			stats: broadcast::channel(1).0,
			telemetry: Default::default(),
			context: VideoStreamContext {
				hdr10_plus: dolby_vision.is_none(),
				dolby_vision,
				format,
				fps: 60,
				packet_size: 1392,
				..Default::default()
			},
			config: VideoStreamConfig::default(),
			handover: Default::default(),
		},
		Packetizer::new(false, keys),
		EncoderLink {
			credits: credits.clone(),
			generation: first,
			key_frame: broadcast::channel(1).0,
			parity_level: Default::default(),
			packet_buffers: None,
			done: Default::default(),
		},
		watch::channel(Default::default()).1,
		watch::channel(Default::default()).1,
		auth_rx,
	));
	let submit = |peak: Option<f32>| {
		let (complete, pending) = oneshot::channel();
		let now = std::time::Instant::now();
		let (credit, outstanding) = credits.take();
		tx.try_send(ConsumerMessage::Frame(
			FrameContext {
				created_at: now,
				source_time: now,
				new_content: true,
				auto_hdr: None,
				vrr_capture: false,
				capture_origin: Default::default(),
				channel_wait: Duration::ZERO,
				import: Duration::ZERO,
				convert: Duration::ZERO,
				slot_wait: Duration::ZERO,
				outstanding: outstanding as u8,
				submit: Duration::ZERO,
				submitted_at: now,
				inject_hdr: false,
				recovers_invalidation: false,
				hdr_metadata: None,
				luminance: peak.map(LuminanceSample::test_sample),
				inject_hdr10_plus: dolby_vision.is_none(),
				inject_dolby_vision: dolby_vision.is_some(),
			},
			PacketFuture::Native(pending),
			credit,
		))
		.unwrap();
		complete
	};
	let packet = || {
		Ok(Packet {
			data: if codec == VideoCodec::Av1 {
				vec![0x12, 0, 0x32, 1, 0x81]
			} else {
				vec![0, 0, 0, 1, 0x26, 1, 0x80]
			},
			is_key_frame: true,
			asks_acknowledgement: false,
		})
	};

	// The second packet is ready first, while both credits are occupied.
	let missing = submit(Some(123.0));
	submit(Some(321.0)).send(packet()).unwrap();
	assert!(!credits.available());
	missing
		.send(Err(EncodeError::native("synthetic readback drop")))
		.unwrap();
	assert!(matches!(
		receive(&mut received).await,
		Some(VideoPacketMessage::Batch(_))
	));
	assert_eq!(credits.outstanding(), 0);

	// Change authorization while an old future is outstanding. The old
	// message precedes reset, but its measurement is no longer publishable.
	let old = submit(Some(400.0));
	auth.send_replace(authorization(resumed));
	let (applied, waiting) = oneshot::channel();
	tx.send(ConsumerMessage::ResetCounters(EpochActivation {
		gate: None,
		generation: resumed,
		applied,
	}))
	.await
	.unwrap();
	old.send(packet()).unwrap();
	assert!(matches!(
		receive(&mut received).await,
		Some(VideoPacketMessage::Batch(_))
	));
	let Some(VideoPacketMessage::BeginEpoch { ready, .. }) = receive(&mut received).await else {
		panic!("expected activation after old frame");
	};
	ready.send(()).unwrap();
	assert_eq!(
		tokio::time::timeout(Duration::from_secs(2), waiting)
			.await
			.unwrap()
			.unwrap(),
		Ok(())
	);
	submit(None).send(packet()).unwrap();
	submit(Some(600.0)).send(packet()).unwrap();
	for _ in 0..2 {
		assert!(matches!(
			receive(&mut received).await,
			Some(VideoPacketMessage::Batch(_))
		));
	}
	drop(tx);
	consumer.await.unwrap().unwrap();

	let trace = trace.0.lock().unwrap();
	let trace = std::str::from_utf8(&trace).unwrap();
	let records = trace
		.lines()
		.filter(|line| line.contains("HDR luminance at packet enqueue"))
		.collect::<Vec<_>>();
	assert_eq!(records.len(), 2, "{trace}");
	let message = if dolby_vision.is_some() {
		"Prepared Dolby Vision RPU"
	} else if codec == VideoCodec::Av1 {
		"Prepared HDR10+ metadata OBU"
	} else {
		"Prepared HDR10+ prefix SEI"
	};
	let inserted = trace.lines().filter(|line| line.contains(message)).collect::<Vec<_>>();
	assert_eq!(inserted.len(), 2, "{trace}");
	assert!(inserted[0].contains("generation=1 frame=1"), "{}", inserted[0]);
	assert!(inserted[1].contains("generation=2 frame=2"), "{}", inserted[1]);

	assert!(
		records[0].contains("generation=1 frame=1 peak_nits=321.0"),
		"{}",
		records[0]
	);
	assert!(
		records[1].contains("generation=2 frame=2 peak_nits=600.0"),
		"{}",
		records[1]
	);
}
