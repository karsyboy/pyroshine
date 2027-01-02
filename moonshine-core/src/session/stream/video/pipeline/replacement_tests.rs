//! An encoder that stops working in the middle of a stream, on real hardware:
//! a new one carries on for the same client, or the stream ends soon.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::backend::{EncodeError, PacketFuture};
use super::stall_tests::{Stream, context, until};
use super::*;
use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat};

/// Breaks the encoders of one encoding thread like a reset of the video engine:
/// the driver refuses every frame until there is a new encoder.
#[derive(Default)]
struct Breaker {
	created: AtomicU32,
	/// The encoders before this one refuse frames.
	broken_below: AtomicU32,
	/// Frames are accepted, but come back damaged.
	on_readback: AtomicBool,
	/// When a broken encoder was given a frame.
	refused: Mutex<Vec<Instant>>,
}

impl Breaker {
	fn break_current(&self) {
		self.broken_below
			.store(self.created.load(Ordering::SeqCst), Ordering::SeqCst);
	}
}

thread_local! {
	static BREAKER: RefCell<Option<Arc<Breaker>>> = const { RefCell::new(None) };
}

pub(super) fn encoder_created() {
	BREAKER.with_borrow(|breaker| {
		if let Some(breaker) = breaker {
			breaker.created.fetch_add(1, Ordering::SeqCst);
		}
	});
}

/// The answer of a broken encoder; `None` for one that works.
pub(super) fn broken_encode() -> Option<Result<PacketFuture, EncodeError>> {
	BREAKER.with_borrow(|breaker| {
		let breaker = breaker.as_ref()?;
		if breaker.created.load(Ordering::SeqCst) > breaker.broken_below.load(Ordering::SeqCst) {
			return None;
		}
		breaker.refused.lock().unwrap().push(Instant::now());
		let error = EncodeError::native("the test broke this encoder");
		if !breaker.on_readback.load(Ordering::SeqCst) {
			return Some(Err(error));
		}
		let (reply, future) = tokio::sync::oneshot::channel();
		let _ = reply.send(Err(error));
		Some(Ok(PacketFuture::Native(future)))
	})
}

fn start(context: &VideoContext, encoder: EncoderPreference) -> (Stream, Arc<Breaker>) {
	let breaker = Arc::new(Breaker::default());
	let theirs = breaker.clone();
	let stream = Stream::start_with(context, encoder, move || BREAKER.set(Some(theirs)));
	(stream, breaker)
}

/// Captures at 50 FPS until a key frame is sent; its number.
fn next_key_frame(stream: &mut Stream, last: &mut u32, limit: Duration) -> Option<u32> {
	let started = Instant::now();
	while started.elapsed() < limit {
		stream.offer();
		if let Some(stats) = until(Duration::from_millis(20), || stream.stats.try_recv().ok()) {
			if stats.is_key_frame {
				return Some(stats.frame_number);
			}
			*last += 1;
			assert_eq!(stats.frame_number, *last, "the client misses a frame");
		}
	}
	None
}

/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core broken_encoder -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video or VA-API GPU: MOONSHINE_TEST_GPU=1"]
fn a_broken_encoder_is_replaced_for_the_same_client_on_gpu() {
	const SOON: Duration = Duration::from_secs(5);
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
		let (mut stream, breaker) = start(&context, encoder);
		let mut last = 0;
		assert_eq!(next_key_frame(&mut stream, &mut last, SOON), Some(1), "{encoder:?}");
		last = 1;
		for on_readback in [false, true] {
			// An encoder that works is kept.
			let healthy = Duration::from_millis(500);
			assert_eq!(next_key_frame(&mut stream, &mut last, healthy), None, "{encoder:?}");
			assert!(last > 10, "{encoder:?}: {last} frames");
			breaker.on_readback.store(on_readback, Ordering::SeqCst);
			breaker.break_current();
			let broken = Instant::now();
			// The client's numbers go on, with a key frame.
			let first = next_key_frame(&mut stream, &mut last, SOON);
			last += 1;
			assert_eq!(first, Some(last), "{encoder:?}");
			eprintln!(
				"{encoder:?}: a new encoder after {:?} (readback: {on_readback})",
				broken.elapsed()
			);
		}

		// A client that resumes while its encoder is broken starts at frame 1.
		breaker.break_current();
		let broken = Duration::from_millis(500);
		assert_eq!(next_key_frame(&mut stream, &mut last, broken), None);
		let waiting = stream.resume();
		assert_eq!(next_key_frame(&mut stream, &mut last, SOON), Some(1), "{encoder:?}");
		assert_eq!(waiting.blocking_recv().unwrap(), Ok(()));
		assert_eq!(breaker.created.load(Ordering::SeqCst), 4, "{encoder:?}");
		let _ = stream.stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
		let ended = stream.ended.recv_timeout(SOON).expect("a clean end");
		assert!(ended.cause.is_none(), "{encoder:?}: {:?}", ended.cause);

		// No encoder works any more: the stream ends and says why.
		let (mut stream, breaker) = start(&context, encoder);
		assert_eq!(next_key_frame(&mut stream, &mut 0, SOON), Some(1), "{encoder:?}");
		breaker.broken_below.store(u32::MAX, Ordering::SeqCst);
		let broken = Instant::now();
		let mut created_at = Vec::new();
		let mut resumed = None;
		let ended = until(Duration::from_secs(45), || {
			stream.offer();
			std::thread::sleep(Duration::from_millis(20));
			let created = breaker.created.load(Ordering::SeqCst) as usize;
			created_at.resize(created, Instant::now());
			// The third encoder fails after 2 s, and the next one follows 2 s later.
			if resumed.is_none() && created == 3 && created_at[2].elapsed() > Duration::from_millis(2600) {
				resumed = Some((Instant::now(), stream.resume()));
			}
			stream.ended.try_recv().ok()
		})
		.expect("the stream ends");
		eprintln!("{encoder:?}: ended after {:?}", broken.elapsed());
		// A client that resumes during a pause gets the next encoder at once.
		let (resumed, waiting) = resumed.expect("a client resumed");
		assert_eq!(waiting.blocking_recv().unwrap(), Ok(()), "{encoder:?}");
		let waited = created_at[3] - resumed;
		assert!(waited < Duration::from_secs(1), "{encoder:?}: {waited:?}");
		let cause = ended.cause.expect("the stream names its cause").detail;
		assert!(cause.contains("new ones did not work either"), "{encoder:?}: {cause}");
		assert!(breaker.created.load(Ordering::SeqCst) > 4, "{encoder:?}");
	}
	assert!(streamed > 0, "no HEVC encoder on this GPU");
}

/// On a still screen each lost frame asks for a key frame, and so for a repeat.
/// The one that gives the encoder up must not: it would be encoded by the same
/// encoder and delay the next one.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core given_up -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn an_encoder_that_was_given_up_gets_no_more_frames_on_gpu() {
	const SOON: Duration = Duration::from_secs(5);
	let runtime = tokio::runtime::Runtime::new().unwrap();
	let _runtime = runtime.enter();
	let (mut stream, breaker) = start(&context(), EncoderPreference::Vulkan);
	breaker.on_readback.store(true, Ordering::SeqCst);
	for next in [2, 3] {
		stream.send();
		let key_frame = until(SOON, || stream.stats.try_recv().ok().filter(|stats| stats.is_key_frame));
		assert!(key_frame.is_some(), "the encoder works");
		breaker.refused.lock().unwrap().clear();
		breaker.break_current();
		stream.key_frames.send(()).unwrap();
		until(SOON, || (breaker.created.load(Ordering::SeqCst) == next).then_some(())).expect("a new encoder");
		let refused = breaker.refused.lock().unwrap();
		// The first failure after two seconds gives the encoder up
		// (`FailurePolicy`), counted from when the consumer saw the first one.
		let given_up = refused[0] + Duration::from_millis(2005);
		let late = refused.iter().filter(|at| **at >= given_up).count();
		eprintln!("{} frames refused, {late} of them after two seconds", refused.len());
		assert!(refused.len() > 10, "the screen was repeated");
		assert!(late <= 1, "{late} frames after two seconds");
	}
	let _ = stream.stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
	stream.ended.recv_timeout(SOON).expect("a clean end");
}
