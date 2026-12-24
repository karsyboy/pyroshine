//! `GET /bandwidth-probe?bytes=<n>`: a client times the download to choose the
//! bitrate that it starts with. PyroWave's own probe is in `bandwidth.rs`.
//!
//! This host stops writing after [`SEND_FOR`]. On a slow link the body ends early
//! then, and the client measures what arrived; it is chunked for that reason.

use std::convert::Infallible;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::{Duration, Instant};

use futures_util::stream;
use http_body_util::{BodyExt, StreamBody};
use hyper::Response;
use hyper::body::{Bytes, Frame};
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE};
use tokio::sync::{OwnedSemaphorePermit, oneshot};

use super::bandwidth::ResponseBody;

pub(super) const PATH: &str = "/bandwidth-probe";
/// `BandwidthProbeVersion` in `/serverinfo`.
pub(crate) const VERSION: u32 = 1;

/// Nightjar asks for this many.
const DEFAULT_BYTES: usize = 4 * 1024 * 1024;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const SEND_FOR: Duration = Duration::from_secs(3);
/// A client that stops reading holds its place no longer than this.
const PATIENCE: Duration = Duration::from_secs(10);
const CHUNK_BYTES: usize = 64 * 1024;
/// How many clients measure at once.
pub(super) const SLOTS: usize = 2;

/// The bytes a request gets; `None` for what is not a number.
pub(super) fn requested(bytes: Option<&str>) -> Option<usize> {
	match bytes {
		None => Some(DEFAULT_BYTES),
		Some(text) => text.trim().parse::<usize>().ok().map(|bytes| bytes.clamp(1, MAX_BYTES)),
	}
}

/// Keep little unsent data in the socket, which the link would otherwise still
/// have to carry after the last write. What is on its way does not count.
pub(super) fn limit_unsent(connection: BorrowedFd<'_>) {
	const UNSENT_BYTES: libc::c_int = 128 * 1024;
	let value = UNSENT_BYTES;
	// SAFETY: the descriptor is borrowed, so it is open, and the option reads the
	// c_int that the pointer and length name.
	let result = unsafe {
		libc::setsockopt(
			connection.as_raw_fd(),
			libc::IPPROTO_TCP,
			libc::TCP_NOTSENT_LOWAT,
			(&raw const value).cast(),
			std::mem::size_of::<libc::c_int>() as libc::socklen_t,
		)
	};
	if result != 0 {
		let error = std::io::Error::last_os_error();
		tracing::debug!(%error, "Cannot limit the unsent data of a bandwidth probe");
	}
}

pub(super) fn response(bytes: usize, permit: OwnedSemaphorePermit) -> Response<ResponseBody> {
	Response::builder()
		.header(CONTENT_TYPE, "application/octet-stream")
		.header(CACHE_CONTROL, "no-store")
		.body(body(bytes, permit, SEND_FOR, PATIENCE))
		.expect("fixed response headers")
}

fn body(bytes: usize, permit: OwnedSemaphorePermit, send_for: Duration, patience: Duration) -> ResponseBody {
	let (sending, sent) = oneshot::channel::<()>();
	// The body is only asked for more while the client reads.
	tokio::spawn(async move {
		let _ = tokio::time::timeout(patience, sent).await;
		drop(permit);
	});
	// Bytes that nothing on the way can compress.
	let mut chunk = vec![0; CHUNK_BYTES];
	let filled = aws_lc_rs::rand::fill(&mut chunk);
	if filled.is_err() {
		tracing::debug!("The bandwidth probe sends zeros");
	}
	let deadline = Instant::now() + send_for;
	let chunks = stream::unfold(
		(bytes, Bytes::from(chunk), sending),
		move |(left, chunk, sending)| async move {
			if left == 0 || Instant::now() >= deadline {
				return None;
			}
			let length = left.min(CHUNK_BYTES);
			let frame = Ok::<_, Infallible>(Frame::data(chunk.slice(..length)));
			Some((frame, (left - length, chunk, sending)))
		},
	);
	StreamBody::new(chunks).boxed_unsync()
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use tokio::sync::Semaphore;

	use super::*;

	#[test]
	fn a_request_gets_a_bounded_number_of_bytes() {
		assert_eq!(requested(None), Some(DEFAULT_BYTES));
		assert_eq!(requested(Some("4194304")), Some(4_194_304));
		assert_eq!(requested(Some("0")), Some(1));
		assert_eq!(requested(Some("999999999999")), Some(MAX_BYTES));
		for wrong in ["lots", "-1", "", "99999999999999999999999"] {
			assert_eq!(requested(Some(wrong)), None, "{wrong}");
		}
	}

	#[tokio::test]
	async fn the_body_ends_with_the_bytes_or_the_time() {
		let slots = Arc::new(Semaphore::new(1));
		let permit = || slots.clone().try_acquire_owned().unwrap();
		let whole = body(CHUNK_BYTES * 2 + 5, permit(), SEND_FOR, PATIENCE);
		assert_eq!(whole.collect().await.unwrap().to_bytes().len(), CHUNK_BYTES * 2 + 5);
		// Its place is free for the next one.
		let permit = tokio::time::timeout(Duration::from_secs(5), slots.clone().acquire_owned())
			.await
			.unwrap()
			.unwrap();
		let late = body(CHUNK_BYTES, permit, Duration::ZERO, PATIENCE);
		assert!(late.collect().await.unwrap().to_bytes().is_empty());
	}

	#[tokio::test]
	async fn a_client_that_reads_nothing_loses_its_place() {
		let slots = Arc::new(Semaphore::new(1));
		let permit = slots.clone().try_acquire_owned().unwrap();
		let _unread = body(MAX_BYTES, permit, SEND_FOR, Duration::from_millis(20));
		assert_eq!(slots.available_permits(), 0);
		let free = tokio::time::timeout(Duration::from_secs(5), slots.acquire()).await;
		assert!(free.is_ok());
	}
}
