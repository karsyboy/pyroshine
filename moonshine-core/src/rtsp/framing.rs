//! Reads one bounded RTSP request from a connection.

use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;

/// Bound for the request line and headers.
pub(super) const MAX_RTSP_HEADER_BYTES: usize = 16 * 1024;

/// Bound for a request body (Moonlight's ANNOUNCE SDP is a few KiB).
pub(super) const MAX_RTSP_BODY_BYTES: usize = 64 * 1024;

/// Why an RTSP request could not be framed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RtspRequestError {
	/// The peer closed the connection before sending a complete request.
	Incomplete,
	HeaderTooLarge,
	BodyTooLarge,
	InvalidContentLength,
	InvalidEncryptedFrame,
	AuthenticationFailed,
	Replay,
	NonceExhausted,
	Io(std::io::ErrorKind),
}

/// Incremental, bounded framing of one RTSP request (request line, headers
/// and a `Content-Length` body). Bytes are scanned once; nothing is parsed or
/// copied until the request is complete.
#[derive(Default)]
pub(super) struct RtspRequestFramer {
	pub(super) buffer: Vec<u8>,
	scanned: usize,
	pub(super) total_length: Option<usize>,
}

impl RtspRequestFramer {
	/// Append received bytes; returns the complete request once available.
	pub(super) fn push(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>, RtspRequestError> {
		self.buffer.extend_from_slice(data);
		if self.total_length.is_none() {
			// Resume the terminator search across reads that split it.
			let from = self.scanned.saturating_sub(3);
			match find_subsequence(&self.buffer[from..], b"\r\n\r\n") {
				Some(position) => {
					let header_length = from + position + 4;
					if header_length > MAX_RTSP_HEADER_BYTES {
						return Err(RtspRequestError::HeaderTooLarge);
					}
					let body_length = content_length(&self.buffer[..header_length])?;
					if body_length > MAX_RTSP_BODY_BYTES {
						return Err(RtspRequestError::BodyTooLarge);
					}
					self.total_length = Some(header_length + body_length);
				},
				None if self.buffer.len() > MAX_RTSP_HEADER_BYTES => return Err(RtspRequestError::HeaderTooLarge),
				None => {
					self.scanned = self.buffer.len();
					return Ok(None);
				},
			}
		}
		match self.total_length {
			Some(total) if self.buffer.len() >= total => {
				// One request per connection; ignore anything after it.
				self.buffer.truncate(total);
				Ok(Some(std::mem::take(&mut self.buffer)))
			},
			_ => Ok(None),
		}
	}
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	haystack.windows(needle.len()).position(|window| window == needle)
}

/// Body length declared by the request headers (absent means no body).
fn content_length(head: &[u8]) -> Result<usize, RtspRequestError> {
	let mut length = None;
	for line in head.split(|&byte| byte == b'\n').skip(1) {
		let line = line.strip_suffix(b"\r").unwrap_or(line);
		let Some(colon) = line.iter().position(|&byte| byte == b':') else {
			continue;
		};
		if !line[..colon].trim_ascii().eq_ignore_ascii_case(b"content-length") {
			continue;
		}
		let value = line[colon + 1..].trim_ascii();
		if value.is_empty() || value.len() > 10 || !value.iter().all(u8::is_ascii_digit) {
			return Err(RtspRequestError::InvalidContentLength);
		}
		let value: usize = std::str::from_utf8(value)
			.ok()
			.and_then(|value| value.parse().ok())
			.ok_or(RtspRequestError::InvalidContentLength)?;
		if length.is_some_and(|length| length != value) {
			return Err(RtspRequestError::InvalidContentLength);
		}
		length = Some(value);
	}
	Ok(length.unwrap_or(0))
}

pub(super) async fn read_rtsp_request<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, RtspRequestError> {
	let mut framer = RtspRequestFramer::default();
	let mut chunk = [0u8; 4096];
	loop {
		let read = reader
			.read(&mut chunk)
			.await
			.map_err(|error| RtspRequestError::Io(error.kind()))?;
		if read == 0 {
			return Err(RtspRequestError::Incomplete);
		}
		if let Some(request) = framer.push(&chunk[..read])? {
			return Ok(request);
		}
	}
}

/// Rewrite Moonlight's request targets into URIs `rtsp_types` accepts: SETUP and
/// ANNOUNCE use a bare `streamid=...` and PLAY uses `/`. Only the request line
/// is changed; headers and the SDP body are passed through untouched.
pub(super) fn normalize_request_target(request: Vec<u8>) -> Vec<u8> {
	let Some(line_end) = find_subsequence(&request, b"\r\n") else {
		return request;
	};
	let Ok(line) = std::str::from_utf8(&request[..line_end]) else {
		return request;
	};
	let mut parts = line.splitn(3, ' ');
	let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next()) else {
		return request;
	};
	let target = if target.starts_with("streamid") {
		format!("rtsp://localhost?{target}")
	} else if method == "PLAY" && target.starts_with('/') {
		format!("rtsp://localhost{target}")
	} else {
		return request;
	};
	let mut normalized = format!("{method} {target} {version}").into_bytes();
	normalized.extend_from_slice(&request[line_end..]);
	normalized
}
