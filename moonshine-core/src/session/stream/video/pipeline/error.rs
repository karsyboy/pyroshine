//! Encoder errors: per-frame recovery and the cause reported when a stream ends.

use super::backend::EncodeError;
use super::failure::{EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess};
use crate::session::stream::video::VideoCodec;
use ash::vk;
use std::sync::atomic::Ordering;

use super::convert;

/// A converter error as the encoder loop handles it. A conversion that ran out
/// its bound left the GPU work pending and the converter unusable (see
/// `InputConverter::submit_and_wait`): like device loss, it stops the stream,
/// without waiting for a queue that would never go idle.
pub(super) fn conversion_error(error: vk::Result) -> EncodeError {
	if error == vk::Result::TIMEOUT {
		EncodeError::Native {
			message: "GPU color conversion did not finish within 5 s; the GPU stopped making progress".into(),
			device_lost: true,
		}
	} else {
		EncodeError::Vulkan(pixelforge::PixelForgeError::Vulkan {
			call: "GPU color conversion",
			result: error,
		})
	}
}

/// Classify an encoder error from a step after the source was converted.
/// Device loss is terminal (every later GPU operation fails the same way, so
/// the loop must stop instead of freezing the stream); any other failure
/// leaves the encoder's reference state unknown, so recovery forces an IDR.
pub(super) fn encoder_failure(stage: EncodeStage, error: &EncodeError) -> EncodeFailure {
	let recovery = if error.device_lost() {
		Recovery::Terminal
	} else {
		Recovery::RequestIdr
	};
	// The source was released after its (synchronous) conversion completed.
	EncodeFailure::new(stage, recovery, SourceAccess::Completed, error.to_string())
		.with_device_lost(error.device_lost())
}

/// Apply a frame failure: release the source only if no GPU work can still
/// read it, and return the recovery, or `Err` when the encoding loop must end.
pub(super) fn apply_failure(
	policy: &mut FailurePolicy,
	failure: &EncodeFailure,
	consumed: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Recovery, LoopError> {
	if failure.releases_source()
		&& let Some(consumed) = consumed
	{
		consumed.store(true, Ordering::Release);
	}
	match policy.record(failure, std::time::Instant::now()) {
		recovery @ (Recovery::Terminal | Recovery::ReplaceEncoder) => Err(LoopError {
			message: failure.to_string(),
			device_lost: failure.device_lost,
			replace_encoder: recovery == Recovery::ReplaceEncoder,
		}),
		recovery => Ok(recovery),
	}
}

/// A failure that ends an encoding loop, and with it the stream unless
/// `replace_encoder` is set.
#[derive(Debug)]
pub(super) struct LoopError {
	pub(super) message: String,
	pub(super) device_lost: bool,
	/// Only the encoder stopped working: a new one may carry on.
	pub(super) replace_encoder: bool,
}

impl From<String> for LoopError {
	fn from(message: String) -> Self {
		Self {
			message,
			device_lost: false,
			replace_encoder: false,
		}
	}
}

impl From<&str> for LoopError {
	fn from(message: &str) -> Self {
		message.to_string().into()
	}
}

impl From<EncodeError> for LoopError {
	fn from(error: EncodeError) -> Self {
		Self {
			message: error.to_string(),
			device_lost: error.device_lost(),
			replace_encoder: false,
		}
	}
}

impl std::fmt::Display for LoopError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.message)
	}
}

/// Why an encoding loop ended the stream.
#[derive(Debug)]
pub(super) enum EncoderError {
	/// The encoder for the negotiated format could not be created.
	Setup(String),
	/// The color converter produced wrong output in its self-check: the
	/// stream would show corrupted colors.
	ColorConversion(convert::SelfCheckFailure),
	/// Encoding failed permanently (device loss or a futile failure streak).
	Runtime(LoopError),
	/// The encoder stopped working, and so did the new ones that replaced it.
	Replaced(LoopError),
}

impl std::fmt::Display for EncoderError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Setup(error) => write!(f, "encoder setup failed: {error}"),
			Self::ColorConversion(failure) => failure.fmt(f),
			Self::Runtime(error) => error.fmt(f),
			Self::Replaced(error) => write!(f, "new encoders fail as well: {error}"),
		}
	}
}

/// The operator-facing cause of an encoder that ended the stream.
pub(super) fn encoder_stop_cause(codec: VideoCodec, error: &EncoderError) -> crate::session::failure::StopCause {
	use crate::session::failure::StopCause;
	let (detail, hint) = match error {
		EncoderError::ColorConversion(failure) => (
			format!(
				"Color conversion to {} produced wrong colors on this GPU ({}), so Pyroshine stopped the stream \
				 instead of sending corrupted video.",
				convert::format_label(failure.format),
				failure.detail
			),
			format!(
				"This is a Pyroshine or GPU driver bug, not a setting: retrying will not help. Use Copy diagnostics on \
				 the Diagnostics page and report it at {}. Meanwhile choose another chroma format or bit \
				 depth, or PyroWave, from the profiles the Color conversion check passes.",
				crate::session::failure::ISSUES_URL
			),
		),
		EncoderError::Setup(error) => (
			format!("The {codec} encoder could not be created for this stream: {error}."),
			"Choose another codec, a lower resolution or 4:2:0 in the client. The Diagnostics page lists \
			 the codec profiles this GPU passed at startup."
				.to_string(),
		),
		EncoderError::Runtime(error) if error.device_lost => (
			format!("The GPU lost its device while encoding {codec}: {error}."),
			"The GPU driver reset or hung. Check the kernel log (journalctl -k -e) for GPU errors; \
			 a driver update or lower load (resolution, frame rate) can help."
				.to_string(),
		),
		EncoderError::Replaced(error) => (
			format!("The {codec} encoder stopped working, and new ones did not work either: {error}."),
			"The GPU's video encoder may have hung. Check the kernel log (journalctl -k -e) for GPU errors, then \
			 reconnect. If it persists, try another codec in the client or restart the PC."
				.to_string(),
		),
		EncoderError::Runtime(error) => (
			format!("The {codec} encoder failed repeatedly and stopped the stream: {error}."),
			"Reconnect to retry. If it persists, try another codec in the client; the service log has \
			 the per-frame errors."
				.to_string(),
		),
	};
	StopCause {
		detail,
		hint: Some(hint),
		unexpected: false,
		reported: false,
	}
}
