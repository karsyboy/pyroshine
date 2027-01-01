//! Owns the FFmpeg shim's encoder and accumulates one syncframe from short capture ticks.

use std::ffi::CStr;
use std::os::raw::c_char;
use std::ptr::{self, NonNull};

use super::{DOLBY_PACKET_MS, DolbyCodec, dolby_payload_bytes};
use crate::session::stream::audio::{AudioChannels, CAPTURE_SAMPLE_RATE};

const FRAME_SAMPLES: usize = (CAPTURE_SAMPLE_RATE * DOLBY_PACKET_MS / 1000) as usize;

#[repr(C)]
struct Encoder {
	_opaque: [u8; 0],
}

unsafe extern "C" {
	fn moonshine_dolby_library() -> *const c_char;
	fn moonshine_dolby_available(name: *const c_char) -> i32;
	fn moonshine_dolby_open(name: *const c_char, channels: i32, bitrate: i32, out: *mut *mut Encoder) -> i32;
	fn moonshine_dolby_free(encoder: *mut Encoder);
	fn moonshine_dolby_encode(
		encoder: *mut Encoder,
		samples: *const f32,
		pts: i64,
		payload: *mut u8,
		capacity: usize,
	) -> i32;
}

fn name(codec: DolbyCodec) -> &'static CStr {
	match codec {
		DolbyCodec::Ac3 => c"ac3",
		DolbyCodec::Eac3 => c"eac3",
	}
}

/// The library that the encoders come from.
pub(super) fn library() -> &'static str {
	// The shim returns a static, NUL-terminated ASCII string.
	unsafe { CStr::from_ptr(moonshine_dolby_library()) }
		.to_str()
		.unwrap_or_default()
}

pub(super) fn available(codec: DolbyCodec) -> bool {
	// The static name is NUL-terminated. The shim serializes library discovery.
	unsafe { moonshine_dolby_available(name(codec).as_ptr()) != 0 }
}

fn open(codec: DolbyCodec, channels: AudioChannels, bitrate: u32) -> Result<NonNull<Encoder>, i32> {
	let mut encoder = ptr::null_mut();
	// The shim writes a unique handle only on success and frees partial state on error.
	let result = unsafe { moonshine_dolby_open(name(codec).as_ptr(), channels as i32, bitrate as i32, &mut encoder) };
	if result < 0 {
		return Err(result);
	}
	Ok(NonNull::new(encoder).expect("successful encoder creation supplies a handle"))
}

pub(in crate::session::stream::audio) struct DolbyEncoder {
	encoder: NonNull<Encoder>,
	/// What the encoder was opened with.
	settings: (DolbyCodec, AudioChannels, u32),
	samples: Box<[f32]>,
	filled: usize,
	pts: i64,
	payload_bytes: usize,
}

// The handle uniquely owns the context, frame and packet. FFmpeg has no thread
// affinity for these encoders, and encoding requires an exclusive borrow.
unsafe impl Send for DolbyEncoder {}

impl DolbyEncoder {
	pub fn new(codec: DolbyCodec, channels: AudioChannels, bitrate: u32) -> Result<Self, i32> {
		Ok(Self {
			encoder: open(codec, channels, bitrate)?,
			settings: (codec, channels, bitrate),
			samples: vec![0.0; FRAME_SAMPLES * channels as usize].into_boxed_slice(),
			filled: 0,
			pts: 0,
			payload_bytes: dolby_payload_bytes(bitrate),
		})
	}

	/// Start over after a failed frame, of which FFmpeg may still hold a part.
	/// Without a new encoder, the old one goes on.
	pub fn reset(&mut self) {
		let (codec, channels, bitrate) = self.settings;
		if let Ok(encoder) = open(codec, channels, bitrate) {
			let failed = std::mem::replace(&mut self.encoder, encoder);
			// Nothing else refers to the replaced handle.
			unsafe { moonshine_dolby_free(failed.as_ptr()) };
			self.pts = 0;
		}
	}

	/// Take only frames of `bytes`: with any other size than the codec's, they fail.
	#[cfg(test)]
	pub fn expect_payload(&mut self, bytes: usize) {
		self.payload_bytes = bytes;
	}

	pub fn fill(&mut self, samples: &mut &[f32], payload: &mut [u8]) -> Result<Option<usize>, i32> {
		let free = &mut self.samples[self.filled..];
		let (taken, rest) = samples.split_at(samples.len().min(free.len()));
		free[..taken.len()].copy_from_slice(taken);
		*samples = rest;
		self.filled += taken.len();
		if self.filled < self.samples.len() {
			return Ok(None);
		}

		let payload = &mut payload[..self.payload_bytes];
		// The shim reads exactly one full interleaved frame, copies at most
		// payload.len() bytes and retains neither slice. This handle is exclusive.
		let result = unsafe {
			moonshine_dolby_encode(
				self.encoder.as_ptr(),
				self.samples.as_ptr(),
				self.pts,
				payload.as_mut_ptr(),
				payload.len(),
			)
		};
		self.filled = 0;
		self.pts += FRAME_SAMPLES as i64;
		if result < 0 {
			return Err(result);
		}
		Ok(Some(result as usize))
	}
}

impl Drop for DolbyEncoder {
	fn drop(&mut self) {
		// The shim releases the handle and all FFmpeg resources it owns exactly once.
		unsafe { moonshine_dolby_free(self.encoder.as_ptr()) };
	}
}
