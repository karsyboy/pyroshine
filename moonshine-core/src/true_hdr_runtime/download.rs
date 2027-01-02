//! Downloads the pinned file, which the hash in the source vouches for: any
//! server may send it, but nothing else is kept.

use std::fs::File;
use std::io::Write;
use std::time::Duration;

use aws_lc_rs::digest;
use http_body_util::BodyExt;
use hyper::Response;
use hyper::body::{Bytes, Incoming};
use hyper::header;
use tokio::sync::mpsc;
use url::Url;

use super::{Pin, RuntimeError, file_error};
use crate::https::Client;

/// Redirects followed from the pinned address.
const REDIRECTS: usize = 3;
/// Pieces of the download that wait for the disk.
const WAITING: usize = 16;

/// Write the pinned file to `file` and hand it back once its size and hash are
/// right. `stall` bounds the wait for the answer and for each piece of it;
/// `progress` gets the bytes received so far. Dropping the future stops the download.
pub(crate) async fn download(
	client: &Client,
	pin: &Pin,
	file: File,
	stall: Duration,
	mut progress: impl FnMut(u64),
) -> Result<File, RuntimeError> {
	let mut body = request(client, pin, stall).await?.into_body();
	// Writing and hashing would hold up the other tasks of an async worker.
	let (pieces, incoming) = mpsc::channel(WAITING);
	let writer = tokio::task::spawn_blocking(move || write(file, incoming));
	let mut received = 0u64;
	let outcome = loop {
		let frame = match tokio::time::timeout(stall, body.frame()).await {
			Ok(Some(Ok(frame))) => frame,
			Ok(Some(Err(error))) => break Err(RuntimeError::Network(format!("The download broke off: {error}"))),
			Ok(None) => break Ok(()),
			Err(_) => break Err(RuntimeError::Stalled(stall.as_secs())),
		};
		let Ok(piece) = frame.into_data() else { continue };
		received += piece.len() as u64;
		if received > pin.size {
			break Err(wrong_size(pin, received));
		}
		if pieces.send(piece).await.is_err() {
			// The writer failed and says why below.
			break Ok(());
		}
		progress(received);
	};
	drop(pieces);
	let written = writer.await.map_err(|error| RuntimeError::Network(error.to_string()))?;
	outcome?;
	let (file, sha256) = written.map_err(file_error("save the download"))?;
	if received != pin.size {
		return Err(wrong_size(pin, received));
	}
	if sha256 != pin.sha256 {
		return Err(RuntimeError::WrongHash);
	}
	Ok(file)
}

fn write(mut file: File, mut incoming: mpsc::Receiver<Bytes>) -> std::io::Result<(File, String)> {
	let mut hash = digest::Context::new(&digest::SHA256);
	while let Some(piece) = incoming.blocking_recv() {
		hash.update(&piece);
		file.write_all(&piece)?;
	}
	Ok((file, hex::encode(hash.finish())))
}

fn wrong_size(pin: &Pin, got: u64) -> RuntimeError {
	RuntimeError::WrongSize {
		got,
		expected: pin.size,
	}
}

/// The answer that has the file, after redirects.
async fn request(client: &Client, pin: &Pin, stall: Duration) -> Result<Response<Incoming>, RuntimeError> {
	let mut url = pin.url.clone();
	for _ in 0..=REDIRECTS {
		let response = tokio::time::timeout(stall, client.get(&url, "application/octet-stream"))
			.await
			.map_err(|_| RuntimeError::Stalled(stall.as_secs()))?
			.map_err(RuntimeError::Network)?;
		let status = response.status();
		if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
			url = redirected(&url, &response)?;
			continue;
		}
		if status != hyper::StatusCode::OK {
			return Err(RuntimeError::Status(status.as_u16()));
		}
		let announced = response
			.headers()
			.get(header::CONTENT_LENGTH)
			.and_then(|length| length.to_str().ok()?.parse().ok());
		return match announced {
			Some(size) if size != pin.size => Err(wrong_size(pin, size)),
			_ => Ok(response),
		};
	}
	Err(RuntimeError::Redirect("it redirected too often"))
}

fn redirected(from: &Url, response: &Response<Incoming>) -> Result<Url, RuntimeError> {
	let to = response
		.headers()
		.get(header::LOCATION)
		.and_then(|location| from.join(location.to_str().ok()?).ok())
		.ok_or(RuntimeError::Redirect("it redirected to no valid address"))?;
	if to.scheme() != "https" {
		return Err(RuntimeError::Redirect("it redirected to an address without HTTPS"));
	}
	Ok(to)
}
