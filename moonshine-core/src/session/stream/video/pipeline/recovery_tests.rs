//! How soon the encoding loop answers a client that lost a frame, on real
//! hardware.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::stall_tests::{Stream, context, until};
use super::*;
use crate::session::stream::video::handle::ReferenceReport;
use crate::session::stream::video::transport::packetizer::FrameType;
use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat};

const SOON: Duration = Duration::from_secs(5);
/// The test stream runs at 60 FPS.
const INTERVAL: Duration = Duration::from_micros(16_667);

fn next(stream: &mut Stream) -> FrameStats {
	until(SOON, || stream.stats.try_recv().ok()).expect("a frame is sent")
}

/// The first frame that is a key frame or shows a new capture. On a busy machine
/// a repeat of the last picture can come before it.
fn next_answer(stream: &mut Stream) -> FrameStats {
	loop {
		let stats = next(stream);
		if stats.is_key_frame || stats.content_time.is_some() {
			return stats;
		}
	}
}

/// The loop spends most of each interval waiting for a capture. What the client
/// asks for meanwhile shapes the frame that ends the wait, or the replay that
/// follows it when the picture stands still.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core request_during_the_capture_wait -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video or VA-API GPU: MOONSHINE_TEST_GPU=1"]
fn a_request_during_the_capture_wait_shapes_the_next_frame_on_gpu() {
	let runtime = tokio::runtime::Runtime::new().unwrap();
	let _runtime = runtime.enter();
	let mut streamed = 0;
	for encoder in [
		EncoderPreference::Vulkan,
		EncoderPreference::Vaapi,
		EncoderPreference::Nvenc,
	] {
		let context = context();
		let (hevc, chroma, depth) = (VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Eight);
		let format = NegotiatedVideoFormat::sdr(hevc, chroma, depth, ColorRange::Limited);
		let probed = match encoder {
			EncoderPreference::Vaapi => vaapi::probe(&context, format),
			EncoderPreference::Nvenc => nvenc::probe(&context, format),
			_ => crate::healthcheck::probe_vulkan_capabilities(&context, pixelforge::Codec::H265, chroma, depth),
		};
		if let Err(reason) = probed {
			eprintln!("{encoder:?}: skipped ({reason})");
			continue;
		}
		streamed += 1;
		let mut stream = Stream::start(&context, encoder);
		stream.send();
		assert!(next_answer(&mut stream).is_key_frame, "{encoder:?}: the first frame");
		stream.send();
		let last = next_answer(&mut stream);
		assert!(!last.is_key_frame, "{encoder:?}: an ordinary frame");

		stream.send_after(|| assert!(stream.key_frames.send(()).is_ok()));
		let answer = next_answer(&mut stream);
		assert!(answer.is_key_frame, "{encoder:?}: the capture after a request");
		stream.send();
		assert!(
			!next_answer(&mut stream).is_key_frame,
			"{encoder:?}: one request, one key frame"
		);

		// No reference from before the loss is left, so a key frame answers it.
		let lost = ReferenceReport::Lost {
			first: 1,
			last: answer.frame_number + 1,
		};
		stream.send_after(|| assert!(stream.losses.send(lost).is_ok()));
		assert!(
			next_answer(&mut stream).is_key_frame,
			"{encoder:?}: the capture after a loss report"
		);

		// An older reference is left: the frame predicts from it.
		stream.send();
		let predicted = next_answer(&mut stream);
		assert!(!predicted.is_key_frame, "{encoder:?}: an ordinary frame");
		let lost = ReferenceReport::Lost {
			first: predicted.frame_number,
			last: predicted.frame_number,
		};
		stream.send_after(|| assert!(stream.losses.send(lost).is_ok()));
		let recovered = next_answer(&mut stream);
		let sent = stream.frame_type.load(Ordering::SeqCst);
		// Not every NVENC can predict around a lost frame.
		let key_frame = encoder == EncoderPreference::Nvenc && recovered.is_key_frame;
		assert!(
			sent == FrameType::Recovery as u8 || key_frame,
			"{encoder:?}: the capture after one lost frame has type {sent}"
		);

		// Nothing moves: the last picture is sent again when the wait ends.
		let mut waited = Vec::new();
		for phase in 0..12 {
			std::thread::sleep(INTERVAL * 2 + INTERVAL * phase / 12);
			while stream.stats.try_recv().is_ok() {}
			let requested = Instant::now();
			stream.key_frames.send(()).unwrap();
			while !next(&mut stream).is_key_frame {}
			waited.push(requested.elapsed());
		}
		eprintln!("{encoder:?}: key frames of a still picture after {waited:?}");
		// Answered a wait later, none could arrive within an interval. A busy GPU
		// delays some either way.
		let prompt = waited.iter().filter(|waited| **waited < INTERVAL).count();
		assert!(prompt >= 3, "{encoder:?}: {prompt} of 12 within an interval");

		let _ = stream.stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
		let ended = stream.ended.recv_timeout(SOON).expect("a clean end");
		assert!(ended.cause.is_none(), "{encoder:?}: {:?}", ended.cause);
	}
	assert!(streamed > 0, "no HEVC encoder on this GPU");
}
