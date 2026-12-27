use super::color::{BT2408_SDR_REFERENCE_NITS, SCRGB_REFERENCE_WHITE_NITS, drm_fourcc_to_vk};
use super::error::{EncoderError, encoder_stop_cause};
use super::{VideoCodec, convert};
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::video::pipeline::backend::EncodeError;
use crate::session::stream::video::pipeline::conventional::ConsumerMessage;
use crate::session::stream::video::pipeline::conventional::EncoderLink;
use crate::session::stream::video::pipeline::conventional::run_packet_consumer;
use crate::session::stream::video::pipeline::convert::ConvertFormat;
use crate::session::stream::video::pipeline::credits::DEFAULT_FRAMES_IN_FLIGHT;
use crate::session::stream::video::pipeline::io::ConsumerOutputs;
use crate::session::stream::video::transport::fec::FrameFecStatus;
use crate::session::stream::video::transport::packetizer::Packetizer;
use crate::session::stream::video::transport::shard_batch::FrameCredits;
use ash::vk;
use pixelforge::PixelForgeError;

#[tokio::test]
async fn resume_ack_waits_for_transport_epoch_and_reports_activation_failure() {
	const RESUMED: AuthorizationGeneration = AuthorizationGeneration::new(7);
	use super::*;
	for succeeds in [true, false] {
		let (_keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
		let (consumer_tx, consumer_rx) = mpsc::channel(2);
		let (packet_tx, mut packet_rx) = mpsc::channel(2);
		let (stats_tx, _) = broadcast::channel(1);
		let (idr_tx, _) = broadcast::channel(1);
		let (_fec_tx, fec_rx) = watch::channel(FrameFecStatus::default());
		let context = VideoStreamContext {
			fps: 120,
			..Default::default()
		};
		let consumer = tokio::spawn(run_packet_consumer(
			consumer_rx,
			ConsumerOutputs {
				packets: packet_tx,
				stats: stats_tx,
				telemetry: Default::default(),
				context: context.clone(),
				config: VideoStreamConfig::default(),
				handover: Default::default(),
				jumbo: Default::default(),
			},
			Packetizer::new(false, keys_rx),
			EncoderLink {
				credits: Arc::new(FrameCredits::new(DEFAULT_FRAMES_IN_FLIGHT)),
				key_frame: idr_tx,
				parity_level: Default::default(),
				packet_buffers: None,
				done: Default::default(),
			},
			fec_rx,
			watch::channel(Default::default()).1,
			watch::channel(
				crate::session::authorization::StreamAuthorization::new(
					AuthorizationGeneration::new(1),
					std::net::Ipv4Addr::LOCALHOST.into(),
				)
				.unwrap(),
			)
			.1,
		));
		let (applied, mut waiting) = tokio::sync::oneshot::channel();
		consumer_tx
			.send(ConsumerMessage::ResetCounters(EpochActivation {
				generation: RESUMED,
				applied,
			}))
			.await
			.unwrap();
		let Some(VideoPacketMessage::BeginEpoch {
			context: activated,
			generation: RESUMED,
			ready,
		}) = packet_rx.recv().await
		else {
			panic!("reset must order transport activation before acknowledging PLAY");
		};
		assert_eq!(activated, context);
		assert!(matches!(
			waiting.try_recv(),
			Err(tokio::sync::oneshot::error::TryRecvError::Empty)
		));
		if succeeds {
			ready.send(()).unwrap();
		} else {
			drop(ready);
		}
		assert_eq!(waiting.await.unwrap(), if succeeds { Ok(()) } else { Err(()) });
		drop(consumer_tx);
		consumer.await.unwrap().unwrap();
	}
}

#[tokio::test]
async fn stale_fec_feedback_is_ignored_on_consumer_start_and_reset() {
	use super::*;
	let (_keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
	let (consumer_tx, consumer_rx) = mpsc::channel(4);
	let (packet_tx, mut packet_rx) = mpsc::channel(4);
	let (stats_tx, _) = broadcast::channel(1);
	let (idr_tx, _) = broadcast::channel(1);
	// Pre-seed a severe prior-epoch unrecoverable-block report before the
	// consumer even starts (matching a recreated pipeline on reconnect).
	let (fec_tx, fec_rx) = watch::channel(FrameFecStatus {
		serial: 1,
		received_data_packets: 126,
		received_parity_packets: 0,
		total_data_packets: 156,
		fec_percentage: 3,
		..Default::default()
	});
	let parity_level = Arc::new(std::sync::atomic::AtomicU8::new(5));
	let config = VideoStreamConfig::default();
	let expected_initial = config
		.fec(&VideoStreamContext::default())
		.controller(false)
		.percentage();
	let context = VideoStreamContext {
		fps: 60,
		..Default::default()
	};
	let consumer = tokio::spawn(run_packet_consumer(
		consumer_rx,
		ConsumerOutputs {
			packets: packet_tx,
			stats: stats_tx,
			telemetry: Default::default(),
			context: context.clone(),
			config,
			handover: Default::default(),
			jumbo: Default::default(),
		},
		Packetizer::new(false, keys_rx),
		EncoderLink {
			credits: Arc::new(FrameCredits::new(DEFAULT_FRAMES_IN_FLIGHT)),
			key_frame: idr_tx,
			parity_level: parity_level.clone(),
			packet_buffers: None,
			done: Default::default(),
		},
		fec_rx,
		watch::channel(Default::default()).1,
		watch::channel(
			crate::session::authorization::StreamAuthorization::new(
				AuthorizationGeneration::new(1),
				std::net::Ipv4Addr::LOCALHOST.into(),
			)
			.unwrap(),
		)
		.1,
	));
	// Also publish a second stale loss report right before ResetCounters.
	fec_tx.send_replace(FrameFecStatus {
		serial: 2,
		received_data_packets: 100,
		received_parity_packets: 0,
		total_data_packets: 160,
		fec_percentage: 5,
		..Default::default()
	});
	let (applied, waiting) = tokio::sync::oneshot::channel();
	consumer_tx
		.send(ConsumerMessage::ResetCounters(EpochActivation {
			generation: AuthorizationGeneration::new(2),
			applied,
		}))
		.await
		.unwrap();
	let Some(VideoPacketMessage::BeginEpoch { ready, .. }) = packet_rx.recv().await else {
		panic!("expected BeginEpoch");
	};
	ready.send(()).unwrap();
	assert_eq!(waiting.await.unwrap(), Ok(()));
	// Neither the pre-existing nor the pre-reset stale FEC report may escalate parity.
	assert_eq!(
		parity_level.load(std::sync::atomic::Ordering::Relaxed),
		expected_initial
	);

	// Live bitrate updates forward both bitrate_bps and conventional burst_bps.
	consumer_tx
		.send(ConsumerMessage::PacingBitrate(80_000_000))
		.await
		.unwrap();
	let Some(VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps }) = packet_rx.recv().await else {
		panic!("expected PacingBitrate");
	};
	assert_eq!(bitrate_bps, 80_000_000);
	assert_eq!(burst_bps, Some(320_000_000));

	drop(consumer_tx);
	consumer.await.unwrap().unwrap();
}

// DRM fourccs — kept in the test module to document the byte ordering
// explicitly and guard against accidental typos in the production match.
// Layout: fourcc_code(a, b, c, d) = a | b<<8 | c<<16 | d<<24.
const ABGR8888: u32 = 0x34324241; // "AB24"
const XBGR8888: u32 = 0x34324258; // "XB24"
const ARGB8888: u32 = 0x34325241; // "AR24"
const XRGB8888: u32 = 0x34325258; // "XR24"
const ABGR2101010: u32 = 0x30334241; // "AB30"
const XBGR2101010: u32 = 0x30334258; // "XB30"
const ARGB2101010: u32 = 0x30335241; // "AR30"
const XRGB2101010: u32 = 0x30335258; // "XR30"
const ABGR16161616F: u32 = 0x48344241; // "AB4H"
const XBGR16161616F: u32 = 0x48344258; // "XB4H"

#[tokio::test]
async fn conventional_credit_bound_includes_a_delayed_network_queue() {
	use super::*;
	let credits = FrameCredits::new(DEFAULT_FRAMES_IN_FLIGHT);
	let (tx, mut rx) = mpsc::channel(128);
	for _ in 0..DEFAULT_FRAMES_IN_FLIGHT {
		assert!(credits.available());
		let mut batch = super::super::transport::shard_batch::ShardBuf::new(1, 64, 0).into_batch();
		batch.hold_until_release(credits.take().0);
		tx.send(batch).await.unwrap();
	}
	assert!(!credits.available());
	let mut sending = rx.recv().await.unwrap();
	for _ in 0..10 {
		tokio::task::yield_now().await;
		assert!(!credits.available());
	}
	// Handoff/dequeue did not free a credit. Success and all discard/failure
	// paths do, so another capture can be admitted without dropping references.
	sending.notify_sent();
	assert!(credits.available());
	drop(rx);
	assert_eq!(credits.outstanding(), 0);
}

#[test]
fn drm_fourcc_8bit_formats_map_to_byte_order_views() {
	// 8-bit ABGR/XBGR share the same bit layout (alpha vs. padding).
	for fourcc in [ABGR8888, XBGR8888] {
		assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::R8G8B8A8_UNORM));
	}
	for fourcc in [ARGB8888, XRGB8888] {
		assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::B8G8R8A8_UNORM));
	}
}

#[test]
fn drm_fourcc_10bit_formats_map_to_packed_views() {
	for fourcc in [ABGR2101010, XBGR2101010] {
		assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::A2B10G10R10_UNORM_PACK32));
	}
	// Red in the low bits for AB30, blue for AR30: the same channel order
	// as the Vulkan packed format names.
	for fourcc in [ARGB2101010, XRGB2101010] {
		assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::A2R10G10B10_UNORM_PACK32));
	}
}

#[test]
fn drm_fourcc_abgr_xbgr_fp16_maps_to_rgba16f() {
	// Regression guard for the XBGR16161616F (XB4H) case: NVIDIA's Wayland
	// WSI emits the X-variant for FP16 scRGB swapchains, and handling only
	// the A-variant caused 16F buffers to be sampled as 8-bit BGRA and
	// produce garbled pixels.
	for fourcc in [ABGR16161616F, XBGR16161616F] {
		assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::R16G16B16A16_SFLOAT));
	}
}

#[test]
fn drm_fourcc_unknown_is_rejected_instead_of_guessed() {
	// NV12 ("NV12") and RGB565 ("RG16") must not be sampled as 8-bit BGRA.
	for fourcc in [0x3231_564e, 0x3631_4752, 0xDEAD_BEEF] {
		assert!(drm_fourcc_to_vk(fourcc).is_err(), "0x{fourcc:08x}");
	}
}

/// ARCH-001: post-conversion failures keep the reference chain valid with
/// an IDR, except device loss, which ends the stream.
#[test]
fn encoder_failures_are_classified_by_recovery() {
	use super::error::{apply_failure, encoder_failure};
	use super::failure::{EncodeStage, Recovery, SourceAccess};
	let overflow = PixelForgeError::BufferOverflow {
		written: 10,
		capacity: 5,
	};
	let lost = PixelForgeError::DeviceLost;
	let transient = PixelForgeError::Driver("submit failed".to_string());
	let overflow = EncodeError::Vulkan(overflow);
	let lost = EncodeError::Vulkan(lost);
	let transient = EncodeError::Vulkan(transient);
	let native_lost = EncodeError::Native {
		message: "NVENC encode: NV_ENC_ERR_DEVICE_NOT_EXIST".into(),
		device_lost: true,
	};
	let native = EncodeError::native("VA-API coded buffer overflowed");
	for (error, recovery) in [
		(&overflow, Recovery::RequestIdr),
		(&transient, Recovery::RequestIdr),
		(&lost, Recovery::Terminal),
		(&native, Recovery::RequestIdr),
		(&native_lost, Recovery::Terminal),
	] {
		for stage in [EncodeStage::Submit, EncodeStage::Readback] {
			let failure = encoder_failure(stage, error);
			assert_eq!(failure.recovery, recovery, "{error}");
			assert_eq!(failure.source, SourceAccess::Completed);
		}
	}
	let mut policy = super::failure::FailurePolicy::default();
	assert!(matches!(
		apply_failure(&mut policy, &encoder_failure(EncodeStage::Readback, &overflow), None),
		Ok(Recovery::RequestIdr)
	));
	assert!(apply_failure(&mut policy, &encoder_failure(EncodeStage::Readback, &lost), None).is_err());
}

/// An encoder that stopped working while the GPU goes on is replaced; the stop
/// cause of the last one says that new ones were tried.
#[test]
fn new_encoders_that_fail_as_well_are_named_as_the_cause() {
	use super::error::LoopError;
	let error = || LoopError::from("Submit failed: VA-API end picture: internal encoding error (24)");
	let replaced = encoder_stop_cause(VideoCodec::H264, &EncoderError::Replaced(error()));
	assert_eq!(
		replaced.detail,
		"The H.264 encoder stopped working, and new ones did not work either: Submit failed: VA-API end picture: \
		 internal encoding error (24)."
	);
	assert!(replaced.hint.unwrap().contains("journalctl -k"));
}

/// ARCH-001/STAB-004: a failure releases the compositor buffer only when no
/// GPU work can still read it.
#[test]
fn failures_release_the_source_only_after_established_completion() {
	use super::error::apply_failure;
	use super::failure::{EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess};
	use std::sync::atomic::{AtomicBool, Ordering};
	for (source, recovery, released, stops) in [
		(SourceAccess::NotSubmitted, Recovery::DropFrame, true, false),
		(SourceAccess::Completed, Recovery::DropFrame, true, false),
		(SourceAccess::Completed, Recovery::Terminal, true, true),
		(SourceAccess::Unknown, Recovery::Terminal, false, true),
	] {
		let consumed = AtomicBool::new(false);
		let failure = EncodeFailure::new(EncodeStage::Convert, recovery, source, "test");
		let result = apply_failure(&mut FailurePolicy::default(), &failure, Some(&consumed));
		assert_eq!(consumed.load(Ordering::Acquire), released, "{source:?}");
		assert_eq!(result.is_err(), stops, "{source:?}");
	}
}

#[test]
fn device_lost_is_detected_by_driver_result() {
	assert!(EncodeError::Vulkan(PixelForgeError::DeviceLost).device_lost());
	for call in ["vkQueueSubmit2", "vkWaitSemaphores", "vkGetQueryPoolResults"] {
		assert!(
			EncodeError::Vulkan(PixelForgeError::Vulkan {
				call,
				result: vk::Result::ERROR_DEVICE_LOST
			})
			.device_lost()
		);
	}
}

/// Issue #11: a converter self-check failure is reported as a color
/// conversion defect to report, not as an encoder to retry.
#[test]
fn color_conversion_failures_are_reported_as_bugs_not_retries() {
	let cause = encoder_stop_cause(
		VideoCodec::Hevc,
		&EncoderError::ColorConversion(convert::SelfCheckFailure {
			format: ConvertFormat::Nv12,
			detail: "Cb 0/4 by column within a 4x2 block".into(),
		}),
	);
	assert_eq!(
		cause.detail,
		"Color conversion to 4:2:0 8-bit (NV12) produced wrong colors on this GPU (Cb 0/4 by column within a \
		 4x2 block), so Pyroshine stopped the stream instead of sending corrupted video."
	);
	let hint = cause.hint.unwrap();
	assert!(hint.contains("retrying will not help"), "{hint}");
	assert!(hint.contains(crate::session::failure::ISSUES_URL), "{hint}");
	// A setup failure keeps its own advice.
	let setup = encoder_stop_cause(VideoCodec::Av1, &EncoderError::Setup("too small".into()));
	assert!(setup.detail.starts_with("The AV1 encoder could not be created"));
}

#[test]
fn a_stalled_conversion_stops_the_stream_like_device_loss() {
	assert!(super::error::conversion_error(vk::Result::TIMEOUT).device_lost());
	assert!(!super::error::conversion_error(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY).device_lost());
	assert!(super::error::conversion_error(vk::Result::ERROR_DEVICE_LOST).device_lost());
}

/// The reported cause follows the failure's data. Driver wording neither
/// makes a failure a device loss nor hides one.
#[test]
fn the_stop_cause_follows_device_loss_not_its_wording() {
	use super::error::{LoopError, apply_failure, encoder_failure};
	use super::failure::{EncodeStage, FailurePolicy};
	let lost = EncodeError::Native {
		message: "the surface could not be synced".into(),
		device_lost: true,
	};
	let error = apply_failure(
		&mut FailurePolicy::default(),
		&encoder_failure(EncodeStage::Submit, &lost),
		None,
	)
	.unwrap_err();
	let cause = encoder_stop_cause(VideoCodec::Hevc, &EncoderError::Runtime(error));
	assert!(
		cause.detail.starts_with("The GPU lost its device while encoding HEVC"),
		"{}",
		cause.detail
	);

	let mentioned = LoopError::from("an earlier ERROR_DEVICE_LOST was recovered");
	let cause = encoder_stop_cause(VideoCodec::Hevc, &EncoderError::Runtime(mentioned));
	assert!(cause.detail.contains("failed repeatedly"), "{}", cause.detail);
}

#[test]
fn recoverable_errors_and_text_are_not_device_lost() {
	assert!(
		!EncodeError::Vulkan(PixelForgeError::Vulkan {
			call: "vkWaitSemaphores",
			result: vk::Result::TIMEOUT
		})
		.device_lost()
	);
	assert!(!EncodeError::Vulkan(PixelForgeError::Driver(vk::Result::ERROR_DEVICE_LOST.to_string())).device_lost());
}

#[test]
fn sdr_reference_white_constants_match_specs() {
	// scRGB (IEC 61966-2-2): 1.0 == 80 cd/m².
	assert_eq!(SCRGB_REFERENCE_WHITE_NITS, 80.0);
	// ITU-R BT.2408: 203 cd/m² diffuse white for SDR-in-HDR.
	assert_eq!(BT2408_SDR_REFERENCE_NITS, 203.0);
}

/// Review 2026-10-05 PERF-001: replays wait for a fresh capture's chance
/// after media resumes, and never happen while it is not wanted.
#[test]
fn replays_need_demand_and_a_grace_after_resuming() {
	let demand = crate::session::stream::MediaDemand::new();
	let tracker = super::demand::DemandTracker::new(demand.clone());
	let grace = std::time::Duration::from_millis(30);
	std::thread::sleep(grace);
	assert!(tracker.wanted() && tracker.may_replay(grace));
	demand.set(false);
	assert!(!tracker.wanted() && !tracker.may_replay(grace));
	demand.set(true);
	assert!(tracker.wanted());
	assert!(!tracker.may_replay(grace), "the last frame may predate the pause");
	std::thread::sleep(grace);
	assert!(tracker.may_replay(grace));
}

/// Regression: after `LoopExit::Release`, waking `wait_for_epoch_activation`
/// (via reconfigure or unchanged reset) while `!demand.wanted()` must reset
/// `unwanted_since` so the newly built encoder does not immediately re-exit
/// into `LoopExit::Release` before ENet/UDP ping sets `demand.set(true)`.
#[test]
fn epoch_wake_after_detached_release_resets_attach_grace() {
	use super::{ShutdownManager, VideoStreamContext};
	use crate::session::stream::video::handle::VideoReconfigureCommand;
	use std::time::Duration;

	let timeout = super::demand::DETACHED_ENCODER_RELEASE;
	for wake_by_reconfigure in [true, false] {
		let demand = crate::session::stream::MediaDemand::new();
		let tracker = super::demand::DemandTracker::new(demand.clone());
		let stop = ShutdownManager::new();
		let (_frame_tx, frame_rx) = crate::session::capture::admission::capture_channel();
		let (reset_tx, reset_rx) = std::sync::mpsc::channel();
		let (reconfig_tx, reconfig_rx) = std::sync::mpsc::channel();
		let mut context = VideoStreamContext::default();

		// Simulate a client that detached past the release timeout,
		// triggering LoopExit::Release.
		let detached_at = std::time::Instant::now();
		demand.set(false);
		tracker.reset_attach_grace_at(detached_at);
		assert!(!tracker.wanted());
		assert!(
			!tracker.release_due_at(detached_at + timeout - Duration::from_millis(1), timeout),
			"must not release before timeout elapses"
		);
		assert!(
			tracker.release_due_at(detached_at + timeout, timeout),
			"precondition: expired unwanted_since would immediately trigger LoopExit::Release"
		);

		// Client reconnects (PLAY / Reconfigure or Reset) while !demand.wanted()
		// (before ENet control + UDP video ping arrive).
		let (applied_tx, _applied_rx) = tokio::sync::oneshot::channel();
		if wake_by_reconfigure {
			let next_ctx = VideoStreamContext {
				width: 3840,
				height: 2160,
				..VideoStreamContext::default()
			};
			reconfig_tx
				.send(VideoReconfigureCommand {
					context: next_ctx,
					generation: AuthorizationGeneration::new(2),
					continues: false,
					applied: applied_tx,
				})
				.unwrap();
		} else {
			reset_tx
				.send(super::EpochActivation {
					generation: AuthorizationGeneration::new(2),
					applied: applied_tx,
				})
				.unwrap();
		}
		demand.wake();

		let activation =
			super::epoch::wait_for_epoch_activation(&tracker, &mut context, &reset_rx, &reconfig_rx, &stop)
				.expect("epoch activation should wake wait_for_epoch_activation");
		assert_eq!(activation.generation, AuthorizationGeneration::new(2));
		if wake_by_reconfigure {
			assert_eq!((context.width, context.height), (3840, 2160));
		}

		// Still !demand.wanted(), but the attach grace window was reset so the
		// new epoch must not immediately release its encoder.
		assert!(!tracker.wanted());
		let activated_at = std::time::Instant::now();
		assert!(
			!tracker.release_due_at(activated_at, timeout),
			"new epoch must get a fresh DETACHED_ENCODER_RELEASE grace window"
		);
		tracker.reset_attach_grace_at(activated_at);
		assert!(!tracker.release_due_at(activated_at + timeout - Duration::from_millis(1), timeout));
		assert!(tracker.release_due_at(activated_at + timeout, timeout));

		// Delayed UDP video ping sets demand.set(true) while the loop is
		// waiting paused; wait_paused must wake promptly before its 1s poll
		// fallback and observe demand wanted.
		let wakes = tracker.wakes();
		let delayed_demand = demand.clone();
		let pinger = std::thread::spawn(move || {
			std::thread::sleep(Duration::from_millis(10));
			delayed_demand.set(true);
		});
		let wait_started = std::time::Instant::now();
		let _ = tracker.wait_paused(&frame_rx, wakes);
		assert!(tracker.wanted(), "demand.set(true) must wake wait_paused itself");
		assert!(
			wait_started.elapsed() < Duration::from_millis(500),
			"wait_paused should wake promptly on demand, not at its 1s timeout"
		);
		pinger.join().unwrap();
		assert!(!tracker.release_due_at(std::time::Instant::now() + timeout, timeout));

		// If the client disconnects again and stays gone, a fresh release
		// timeout still fires.
		demand.set(false);
		let redetached_at = std::time::Instant::now();
		tracker.reset_attach_grace_at(redetached_at);
		assert!(!tracker.release_due_at(redetached_at + timeout - Duration::from_millis(1), timeout));
		assert!(tracker.release_due_at(redetached_at + timeout, timeout));
	}
}

/// A model of the pinned Pixelforge input-slot contract: two slots,
/// `input_image` returns the current one and `encode` advances. It records
/// which converted content each encode read. The real encoder is pinned to
/// this model by `convert::tests::encoder_input_slots_rotate_on_gpu`.
#[derive(Default)]
struct FakeSlots {
	slots: [Option<char>; 2],
	current: usize,
	encoded: Vec<Option<char>>,
	/// The converter's output buffer: the latest converted content.
	converted: Option<char>,
}

impl FakeSlots {
	/// The conventional loop's per-frame step: convert into the current
	/// input target, then encode that target.
	fn convert_and_encode(&mut self, content: char) {
		use super::backend::EncoderInput;
		let target = self.input_target().unwrap();
		self.slots[target] = Some(content);
		self.converted = Some(content);
		self.encode(target).unwrap();
	}
}

impl super::backend::EncoderInput for FakeSlots {
	type Target = usize;
	type Future = ();
	type Error = ();

	fn input_target(&mut self) -> Result<usize, ()> {
		Ok(self.current)
	}

	fn encode(&mut self, target: usize) -> Result<(), ()> {
		self.encoded.push(self.slots[target]);
		self.current = (self.current + 1) % self.slots.len();
		Ok(())
	}
}

/// Current behavior to retain: a captured frame is encoded from the slot
/// it was just converted into.
#[test]
fn per_frame_encodes_read_the_slot_just_converted() {
	let mut encoder = FakeSlots::default();
	for content in ['A', 'B', 'C', 'D', 'E'] {
		encoder.convert_and_encode(content);
	}
	assert_eq!(encoder.encoded, ['A', 'B', 'C', 'D', 'E'].map(Some).to_vec());
}

/// The pipeline's restore step: copy the converter output into the slot.
fn restore(encoder: &mut FakeSlots, target: usize) -> Result<(), ()> {
	encoder.slots[target] = Some(encoder.converted.ok_or(())?);
	Ok(())
}

/// Review 2026-10-05 BUG-002: with no new frame, a recovery keyframe must
/// encode the latest converted scene, after one, two or many frames, and
/// repeated recoveries keep encoding it.
#[test]
fn static_recovery_encodes_the_latest_converted_frame() {
	for preceding in [1usize, 2, 5] {
		let mut encoder = FakeSlots::default();
		let frames: Vec<char> = ('A'..).take(preceding).collect();
		for &content in &frames {
			encoder.convert_and_encode(content);
		}
		super::conventional::encode_static_recovery(&mut encoder, restore).unwrap();
		let latest = *frames.last().unwrap();
		assert_eq!(
			encoder.encoded.last().copied().flatten(),
			Some(latest),
			"review 2026-10-05 BUG-002: after {preceding} frame(s), static recovery encoded {:?} instead of the latest frame {latest:?}",
			encoder.encoded.last().copied().flatten()
		);
		super::conventional::encode_static_recovery(&mut encoder, restore).unwrap();
		assert_eq!(
			encoder.encoded.last().copied().flatten(),
			Some(latest),
			"repeated recovery"
		);
	}
	// Without a converted frame nothing is submitted.
	let mut encoder = FakeSlots::default();
	assert!(super::conventional::encode_static_recovery(&mut encoder, restore).is_err());
	assert!(encoder.encoded.is_empty());
}
