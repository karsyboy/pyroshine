//! Opens a capture stream and waits for the format and a frame that import.

use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pipewire as pw;

use super::capture_loop::FORMAT_TIMEOUT;
use super::connection::Connection;
use super::pacer;
use super::stream::{CaptureStream, OfferedFormat, StreamFormat, StreamOptions};
use crate::desktop::Target;
use crate::session::capture::admission::CaptureSender;
use crate::session::manager::SessionShutdownReason;

/// Capture `target`. A stream that fails with explicit synchronization is
/// reopened without it.
pub(super) fn open_stream(
	connection: &Connection,
	target: &Target,
	offered: &[OfferedFormat],
	sender: CaptureSender,
	mut options: StreamOptions,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<(CaptureStream, StreamFormat), String> {
	let resolved = connection.resolve(target, stop)?;
	options.request_driven = pacer::probe(&connection.core, &connection.mainloop, resolved.node_id, stop);
	let stream = CaptureStream::connect(&connection.core, &resolved, offered.to_vec(), sender, options.clone())?;
	let error = match wait_format(connection, &stream, &resolved, stop) {
		Ok(format) => return Ok((stream, format)),
		Err(error) => error,
	};
	if options.sync_device.take().is_none() || stop.is_shutdown_triggered() {
		return Err(error);
	}
	tracing::warn!(%error, "Reopening capture with implicit synchronization before desktop commit");
	let sender = stream.replacement_sender();
	drop(stream);
	let resolved = connection.resolve(&resolved, stop)?;
	let stream = CaptureStream::connect(&connection.core, &resolved, offered.to_vec(), sender, options)?;
	let format = wait_format(connection, &stream, &resolved, stop)?;
	Ok((stream, format))
}

pub(crate) fn wait_format(
	connection: &Connection,
	stream: &CaptureStream,
	target: &Target,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<StreamFormat, String> {
	let deadline = Instant::now() + FORMAT_TIMEOUT;
	loop {
		if stop.is_shutdown_triggered() {
			return Err("Desktop setup was cancelled".into());
		}
		connection.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(10)));
		stream.service();
		let (format, failure) = stream.with_status(|s| (s.format, s.failure.clone()));
		if let Some(error) = failure {
			return Err(error);
		}
		if let Some(format) = format {
			let rate = format
				.framerate
				.or(format.max_framerate)
				.map(|r| u64::from(r.num) * 1000 / u64::from(r.denom.max(1)))
				.unwrap_or(0);
			if (format.width, format.height) != (target.mode.width, target.mode.height)
				|| rate.abs_diff(u64::from(target.mode.refresh_millihertz)) > 100
			{
				// Native output acknowledgement and PipeWire renegotiation are
				// asynchronous. In particular, KWin first reports its initial
				// 60 Hz format even after the requested mode has been applied.
				// Keep dispatching until the matching format or the deadline.
				if Instant::now() >= deadline {
					return Err(format!(
						"The desktop negotiated {}x{} at {} mHz instead of {}x{} at {} mHz",
						format.width,
						format.height,
						rate,
						target.mode.width,
						target.mode.height,
						target.mode.refresh_millihertz
					));
				}
				continue;
			}
			if format.color.color_space().is_none_or(|color| color.is_hdr()) {
				return Err("Managed Desktop Mode requires an SDR virtual output".into());
			}
			if stream.validate_frame()? {
				return Ok(format);
			}
		}
		if Instant::now() >= deadline {
			return Err("The desktop did not produce an importable frame within 5 seconds".into());
		}
	}
}
