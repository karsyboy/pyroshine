//! RTSP responses.

use rtsp_types::headers;

use crate::session::dynamic_hdr::Fallback;

pub(super) struct Reply {
	pub(super) response: rtsp_types::Response<Vec<u8>>,
	fallback: Option<Fallback>,
}

impl From<rtsp_types::Response<Vec<u8>>> for Reply {
	fn from(response: rtsp_types::Response<Vec<u8>>) -> Self {
		Self {
			response,
			fallback: None,
		}
	}
}

impl Reply {
	pub(super) fn dynamic_hdr(response: rtsp_types::Response<Vec<u8>>, fallback: Option<Fallback>) -> Self {
		debug_assert!(response.body().is_empty());
		Self { response, fallback }
	}

	pub(super) fn serialize(&self) -> Result<Vec<u8>, rtsp_types::WriteError> {
		let mut bytes = Vec::new();
		self.response.write(&mut bytes)?;
		if let Some(reason) = self.fallback {
			// rtsp-types 0.1.3 orders prefix-related names as equal. Write the
			// fallback header before the final CRLF of the body-free response.
			debug_assert!(bytes.ends_with(b"\r\n\r\n"));
			bytes.truncate(bytes.len() - 2);
			bytes.extend_from_slice(b"X-SS-Dynamic-HDR-Fallback: ");
			bytes.extend_from_slice(reason.wire().as_bytes());
			bytes.extend_from_slice(b"\r\n\r\n");
		}
		Ok(bytes)
	}
}

/// A response whose body tells the client what was wrong.
pub(super) fn text_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
	body: &str,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.header(headers::CONTENT_TYPE, "text/plain")
		.build(body.as_bytes().to_vec())
}

pub(super) fn rtsp_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}
