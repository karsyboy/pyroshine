use super::*;
use crate::session::stream::video::pipeline::credits::DEFAULT_FRAMES_IN_FLIGHT;
use crate::session::stream::video::{VideoStreamConfig, VideoStreamContext};

async fn receive(packets: &mut mpsc::Receiver<VideoPacketMessage>) -> Option<VideoPacketMessage> {
	tokio::time::timeout(Duration::from_secs(2), packets.recv())
		.await
		.expect("packet consumer stalled")
}

#[tokio::test]
async fn hdr_luminance_and_hdr10_plus_follow_packet_futures_across_drops_and_resume() {
	use crate::session::authorization::StreamAuthorization;
	use crate::session::stream::video::pipeline::backend::EncodeError;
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
	let consumer = tokio::spawn(run_packet_consumer(
		rx,
		ConsumerOutputs {
			packets,
			jumbo: Default::default(),
			stats: broadcast::channel(1).0,
			telemetry: Default::default(),
			context: VideoStreamContext {
				hdr10_plus: true,
				format: crate::session::stream::video::NegotiatedVideoFormat::hdr10(
					crate::session::stream::video::VideoCodec::Hevc,
					crate::session::stream::video::ChromaFormat::Yuv420,
					Default::default(),
				),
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
				inject_hdr10_plus: true,
				buffer_index: 0,
			},
			PacketFuture::Native(pending),
			credit,
		))
		.unwrap();
		complete
	};
	let packet = || {
		Ok(Packet {
			data: vec![0, 0, 0, 1, 0x26, 1, 0x80],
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
	let inserted = trace
		.lines()
		.filter(|line| line.contains("Prepared HDR10+ prefix SEI"))
		.collect::<Vec<_>>();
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
